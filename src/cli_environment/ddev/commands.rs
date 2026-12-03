use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{self, Read},
    path::Path,
};

use serde_json::{Value, json};

use super::{MAX_FILE_BYTES, MAX_TOTAL_BYTES};
use crate::cli_environment::{confined, directory_entries, relative, shell_quote};

const MAX_COMMANDS: usize = 100;
const MAX_FILES: usize = 300;
const MAX_SKIPPED: usize = 20;
const MAX_LINE_BYTES: usize = 65_536;
const CONDITIONS: &[&str] = &["OSTypes", "HostBinaryExists", "DBTypes"];
const DIRECTIVES: &[&str] = &[
    "Usage",
    "Description",
    "Example",
    "Aliases",
    "ProjectTypes",
    "OSTypes",
    "HostBinaryExists",
    "DBTypes",
];

pub(super) fn discover(project: &Path, directory: &Path, project_type: Option<&str>) -> Value {
    let mut discovery = Discovery::default();
    discovery.scan(project, &directory.join("commands"), project_type);
    json!({
        "commands":discovery.commands,
        "truncated":discovery.truncated,
        "skipped":discovery.skipped,
        "coverage":"Project scripts from .ddev/commands. Registration order accounts for project command and alias conflicts. Check conditional directives and runtime state separately before use."
    })
}

#[derive(Default)]
struct Discovery {
    commands: Vec<Value>,
    skipped: Vec<String>,
    names: HashSet<String>,
    registered: HashMap<String, String>,
    truncated: bool,
}

impl Discovery {
    fn scan(&mut self, project: &Path, base: &Path, project_type: Option<&str>) {
        let Some(target) = confined(project, base).filter(|path| path.is_dir()) else {
            return;
        };
        let Ok(services) = directory_entries(project, base) else {
            self.skip(format!(
                "{}: could not read project commands",
                target.display()
            ));
            return;
        };
        let mut files = 0;
        let mut remaining = MAX_TOTAL_BYTES;
        'services: for service_directory in services {
            let Some(service) = visible_name(&service_directory) else {
                continue;
            };
            let Some(target) = confined(project, &service_directory) else {
                self.skip(format!("{service}: unreadable or outside the project"));
                continue;
            };
            if !target.is_dir() {
                continue;
            }
            let Ok(entries) = directory_entries(project, &service_directory) else {
                self.skip(format!("{service}: could not read service directory"));
                continue;
            };
            for path in entries {
                let Some(name) = visible_name(&path) else {
                    continue;
                };
                if name.starts_with("README")
                    || name.ends_with(".example")
                    || self.names.contains(name)
                {
                    continue;
                }
                let target = confined(project, &path);
                if target.as_ref().is_some_and(|path| path.is_dir()) {
                    continue;
                }
                if files == MAX_FILES || self.commands.len() == MAX_COMMANDS {
                    self.truncated = true;
                    break 'services;
                }
                files += 1;
                let identity = format!("{service}/{name}");
                let Some(target) = target.filter(|path| path.is_file()) else {
                    self.skip(format!("{identity}: unreadable or outside the project"));
                    continue;
                };
                let limit = remaining.min(MAX_FILE_BYTES + 1);
                let Ok((bytes, complete)) = read_command(&target, limit) else {
                    self.skip(format!("{identity}: unreadable"));
                    continue;
                };
                remaining -= bytes.len();
                if bytes.len() > MAX_FILE_BYTES {
                    self.names.insert(name.to_owned());
                    self.registered
                        .entry(name.to_owned())
                        .or_insert_with(|| identity.clone());
                    self.skip(format!(
                        "{identity}: larger than {MAX_FILE_BYTES} bytes, not read"
                    ));
                    continue;
                }
                if !complete {
                    self.truncated = true;
                    break 'services;
                }
                let text = String::from_utf8_lossy(&bytes);
                if text.contains("\r\n") {
                    self.skip(format!("{identity}: CRLF line endings, which DDEV skips"));
                    continue;
                }
                self.register(
                    project,
                    ServiceCommand {
                        name,
                        service,
                        path: &path,
                        identity,
                        directives: directives(&text),
                    },
                    project_type,
                );
            }
        }
    }

    fn skip(&mut self, reason: String) {
        if self.skipped.len() < MAX_SKIPPED {
            self.skipped.push(reason);
        } else {
            self.truncated = true;
        }
    }

    fn register(
        &mut self,
        project: &Path,
        command: ServiceCommand<'_>,
        project_type: Option<&str>,
    ) {
        let ServiceCommand {
            name,
            service,
            path,
            identity,
            directives,
        } = command;
        let default_usage = format!("{name} [flags] [args]");
        let usage = directives.get("Usage").copied().unwrap_or(&default_usage);
        let word = command_word(usage);
        let owner = match word {
            Some(word) => self.registered.get(word).map(String::as_str),
            None => Some("ddev"),
        };
        if let Some(owner) = owner {
            self.skip(format!(
                "{identity}: '{}' is already used by {owner}, which DDEV skips",
                word.unwrap_or(usage)
            ));
            return;
        }
        if let Some(types) = directives
            .get("ProjectTypes")
            .filter(|value| !value.is_empty())
            && project_type.is_none_or(|value| !types.contains(value))
        {
            return;
        }

        let mut aliases = Vec::new();
        if let Some(raw) = directives.get("Aliases") {
            for name in raw
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                let owner = if name.starts_with('-') {
                    Some("ddev")
                } else {
                    self.registered.get(name).map(String::as_str)
                };
                if let Some(owner) = owner {
                    self.skip(format!(
                        "{identity}: alias '{name}' is already used by {owner}, which DDEV drops"
                    ));
                } else {
                    aliases.push(name);
                }
            }
        }
        let invocation = usage
            .split(' ')
            .next()
            .expect("split returns at least one word");
        self.names.insert(name.to_owned());
        for key in std::iter::once(invocation).chain(aliases.iter().copied()) {
            self.registered
                .entry(key.to_owned())
                .or_insert_with(|| identity.clone());
        }
        if invocation.starts_with('-') {
            self.skip(format!(
                "{identity}: Usage name '{invocation}' starts with '-', so DDEV cannot run it"
            ));
            return;
        }

        let mut report = json!({
            "name":name,"invocation":format!("ddev {}", shell_quote(invocation)),
            "service":service,"runsOn":if service == "host" {"host"} else {"container"},
            "path":relative(project, path),
            "description":directives.get("Description").copied().unwrap_or(name),"usage":usage,
        });
        if let Some(example) = directives.get("Example") {
            report["example"] = json!(example.replace("\\n", "\n"));
        }
        if directives.contains_key("Aliases") {
            report["aliases"] = json!(aliases);
        }
        let conditions: BTreeMap<_, _> = CONDITIONS
            .iter()
            .filter_map(|&key| directives.get(key).map(|&value| (key, value)))
            .collect();
        if !conditions.is_empty() {
            report["unevaluatedConditions"] = json!(conditions);
        }
        self.commands.push(report);
    }
}

struct ServiceCommand<'a> {
    name: &'a str,
    service: &'a str,
    path: &'a Path,
    identity: String,
    directives: BTreeMap<&'a str, &'a str>,
}

fn visible_name(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()
        .filter(|name| !name.starts_with('.'))
}

fn read_command(path: &Path, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut file = File::open(path)?;
    let mut bytes = Vec::new();
    file.by_ref().take(limit as u64).read_to_end(&mut bytes)?;
    let complete = bytes.len() < limit || file.metadata()?.len() == limit as u64;
    Ok((bytes, complete))
}

fn directives(text: &str) -> BTreeMap<&str, &str> {
    let mut result = BTreeMap::new();
    for line in text.split('\n') {
        if line.len() >= MAX_LINE_BYTES {
            return BTreeMap::new();
        }
        let Some((key, raw)) = line
            .strip_suffix('\r')
            .unwrap_or(line)
            .strip_prefix("## ")
            .and_then(|line| line.split_once(':'))
        else {
            continue;
        };
        if DIRECTIVES.contains(&key) {
            result.insert(
                key,
                if key == "Example" {
                    raw.trim_matches(' ')
                } else {
                    raw.trim_matches([' ', '"', '\''])
                },
            );
        }
    }
    result
}

fn command_word(usage: &str) -> Option<&str> {
    let mut words = usage.split(' ').peekable();
    while let Some(word) = words.next() {
        if word == "--" {
            break;
        }
        if word.starts_with('-') {
            let takes_value = !word.contains('=')
                && (word.starts_with("--") || word.len() == 2)
                && !["--json-output", "--skip-hooks", "-j"].contains(&word);
            if takes_value {
                words.next()?;
            }
        } else if !word.is_empty() {
            return Some(word);
        }
    }
    None
}
