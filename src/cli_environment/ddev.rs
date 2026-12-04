use std::{
    collections::BTreeMap,
    env, io,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use yaml_rust2::{
    Yaml, YamlLoader,
    parser::{Event, MarkedEventReceiver, Parser, Tag},
    scanner::TScalarStyle,
    yaml::Hash,
};

use crate::discovery::read_limited;

use super::{confined, directory_entries, executable, readable, shell_quote};

mod commands;

const MAX_CONFIG_FILES: usize = 32;
const MAX_FILE_BYTES: usize = 262_144;
const MAX_TOTAL_BYTES: usize = 1_048_576;
const MAX_YAML_DEPTH: usize = 64;
const MAX_YAML_EVENTS: usize = 32_768;
const INVALID_YAML: &str = "Invalid or unsupported DDEV YAML";
const CORE_TAG: &str = "tag:yaml.org,2002:";
const SCALARS: &[&str] = &[
    "name",
    "type",
    "docroot",
    "composer_root",
    "php_version",
    "nodejs_version",
    "webserver_type",
];
const NESTED: &[(&str, &[&str])] = &[
    ("working_dir", &["web", "db"]),
    ("database", &["type", "version"]),
];

pub(super) fn discover(project: &Path, magento: &Path) -> Option<Environment> {
    let config = magento
        .ancestors()
        .take_while(|path| path.starts_with(project))
        .map(|path| path.join(".ddev/config.yaml"))
        .find(|path| {
            path.parent()
                .and_then(|directory| confined(project, directory))
                .is_some()
                && confined(project, path)
                    .is_some_and(|target| target.is_file() && readable(&target))
        })?;
    let directory = config.parent().expect("DDEV configuration has a parent");
    let executable = env::var_os("PATH").and_then(|path| {
        let name = if cfg!(windows) { "ddev.exe" } else { "ddev" };
        env::split_paths(&path)
            .filter(|entry| entry.is_absolute())
            .map(|entry| entry.join(name))
            .find(|path| path.to_str().is_some() && path.is_file() && executable(path))
    });

    let mut configuration = Configuration::default();
    configuration.error = configuration.load(project, &config).err();
    let (exec_prefix, project_commands) = if configuration.error.is_none() {
        let launcher = executable
            .as_deref()
            .and_then(Path::to_str)
            .unwrap_or("ddev");
        let mut prefix = vec![launcher.to_owned()];
        prefix.extend(configuration.exec_arguments());
        let commands = commands::discover(project, directory, configuration.string("type"));
        (Some(prefix), Some(commands))
    } else {
        (None, None)
    };
    Some(Environment {
        project_root: directory
            .parent()
            .expect("DDEV directory has a parent")
            .to_owned(),
        config_file: config,
        cwd: magento.to_owned(),
        executable,
        configuration,
        exec_prefix,
        project_commands,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Configured,
    MissingLauncher,
    InvalidConfiguration,
}

pub(crate) struct Environment {
    pub(crate) config_file: PathBuf,
    pub(crate) project_root: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) executable: Option<PathBuf>,
    pub(crate) configuration: Configuration,
    /// Argument vector including the launcher and the trailing `--` separator.
    pub(crate) exec_prefix: Option<Vec<String>>,
    project_commands: Option<Value>,
}

impl Environment {
    pub(crate) fn status(&self) -> Status {
        if self.configuration.error.is_some() {
            Status::InvalidConfiguration
        } else if self.executable.is_none() {
            Status::MissingLauncher
        } else {
            Status::Configured
        }
    }

    pub(super) fn report(&self) -> Value {
        let status = match self.status() {
            Status::Configured => "configured",
            Status::MissingLauncher => "missing_launcher",
            Status::InvalidConfiguration => "invalid_configuration",
        };
        let mut report = json!({
            "runtime":"ddev","status":status,"configuration":self.configuration.report(),
            "projectRoot":self.project_root,"cwd":self.cwd,"executable":self.executable,"runtimeProbed":false,
        });
        if let Some(prefix) = &self.exec_prefix {
            let example = prefix
                .iter()
                .map(String::as_str)
                .chain(["php", "-v"])
                .map(shell_quote)
                .collect::<Vec<_>>()
                .join(" ");
            report["execPrefix"] = json!(prefix);
            report["terminalGuidance"] = json!({
                "command":example,"cwd":self.cwd,
                "message":"If execution needs interactive permissions, run the command in your terminal from the reported working directory."
            });
            report["projectCommands"] = json!(self.project_commands);
            report["usage"] = json!(
                "Append the intended command and arguments to execPrefix and run from cwd. The default service is web. Check runtime state before running ddev exec, which starts a stopped project."
            );
        }
        report
    }
}

#[derive(Default)]
pub(crate) struct Configuration {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) settings: BTreeMap<String, Value>,
    pub(crate) sources: BTreeMap<String, PathBuf>,
    pub(crate) error: Option<String>,
}

impl Configuration {
    pub(crate) fn string(&self, key: &str) -> Option<&str> {
        self.settings
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    }

    fn exec_arguments(&self) -> Vec<String> {
        let mut arguments = vec![
            "exec".to_owned(),
            "--raw".to_owned(),
            "--service=web".to_owned(),
        ];
        if let Some(name) = self.string("name") {
            arguments.push(format!("--project={name}"));
        }
        if let Some(directory) = self.string("working_dir.web") {
            arguments.push(format!("--dir={directory}"));
        }
        arguments.push("--".to_owned());
        arguments
    }

    pub(crate) fn report(&self) -> Value {
        let mut report = json!({
            "status":if self.error.is_some() {"invalid_configuration"} else {"parsed"},
            "files":self.files,"settings":self.settings,"sources":self.sources,
            "coverage":"Project YAML execution settings and ordered overrides. Read global configuration, Compose overrides, hooks, and running-container state separately when needed.",
        });
        if let Some(message) = &self.error {
            report["message"] = json!(message);
        }
        report
    }

    fn load(&mut self, project: &Path, config: &Path) -> Result<(), String> {
        self.files.push(config.to_owned());
        let parent = config.parent().expect("DDEV configuration has a parent");
        let entries = directory_entries(project, parent).map_err(|_| {
            format!(
                "DDEV configuration directory could not be read: {}",
                parent.display()
            )
        })?;
        self.files.extend(
            entries
                .into_iter()
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(override_name)
                })
                .take(MAX_CONFIG_FILES),
        );
        if self.files.len() > MAX_CONFIG_FILES {
            return Err(format!(
                "DDEV configuration exceeds the {MAX_CONFIG_FILES} file limit."
            ));
        }
        let mut remaining = MAX_TOTAL_BYTES;
        for file in self.files.clone() {
            let target = confined(project, &file)
                .filter(|target| target.is_file())
                .ok_or_else(|| {
                    format!(
                        "DDEV configuration is unreadable or outside the project: {}",
                        file.display()
                    )
                })?;
            let bytes =
                read_limited(&target, remaining.min(MAX_FILE_BYTES) as u64).map_err(|error| {
                    if error.kind() == io::ErrorKind::InvalidData {
                        format!(
                            "DDEV configuration exceeds the supported size at {}",
                            file.display()
                        )
                    } else {
                        format!("DDEV configuration could not be read: {}", file.display())
                    }
                })?;
            remaining -= bytes.len();
            let doc =
                parse(&bytes).map_err(|message| format!("{message} in {}", file.display()))?;
            self.merge(doc.documents().first().unwrap_or(&Yaml::Null), &file)
                .map_err(|message| format!("{message} in {}", file.display()))?;
        }
        Ok(())
    }

    fn merge(&mut self, document: &Yaml, file: &Path) -> Result<(), String> {
        let mapping = match document {
            Yaml::Hash(mapping) => mapping,
            Yaml::Null => return Ok(()),
            _ => return Err("DDEV YAML must contain a mapping".to_owned()),
        };
        reject_merge_keys(mapping)?;
        for key in SCALARS {
            if let Some(value) = mapping.get(&Yaml::String((*key).to_owned())) {
                self.merge_scalar(key, value, file)?;
            }
        }
        for (key, children) in NESTED {
            let Some(value) = mapping.get(&Yaml::String((*key).to_owned())) else {
                continue;
            };
            if *value == Yaml::Null {
                for child in *children {
                    self.remove(&format!("{key}.{child}"));
                }
                continue;
            }
            let nested = value
                .as_hash()
                .ok_or_else(|| format!("DDEV setting '{key}' must be a mapping"))?;
            reject_merge_keys(nested)?;
            for child in *children {
                if let Some(value) = nested.get(&Yaml::String((*child).to_owned())) {
                    self.merge_scalar(&format!("{key}.{child}"), value, file)?;
                }
            }
        }
        if let Some(value) = mapping.get(&Yaml::String("no_project_mount".to_owned())) {
            let value = value
                .as_bool()
                .ok_or("DDEV setting 'no_project_mount' must be a boolean")?;
            self.insert("no_project_mount", json!(value), file);
        }
        Ok(())
    }

    fn merge_scalar(&mut self, key: &str, value: &Yaml, file: &Path) -> Result<(), String> {
        let text = match value {
            Yaml::Null => {
                self.remove(key);
                return Ok(());
            }
            Yaml::String(text) | Yaml::Real(text) => text.clone(),
            Yaml::Integer(integer) => integer.to_string(),
            _ => return Err(format!("DDEV setting '{key}' must be a scalar")),
        };
        if text.len() > 4096 || text.chars().any(char::is_control) {
            return Err(format!(
                "DDEV setting '{key}' exceeds the scalar bounds or contains control characters"
            ));
        }
        self.insert(key, json!(text), file);
        Ok(())
    }

    fn remove(&mut self, key: &str) {
        self.settings.remove(key);
        self.sources.remove(key);
    }

    fn insert(&mut self, key: &str, value: Value, file: &Path) {
        self.settings.insert(key.to_owned(), value);
        self.sources.insert(key.to_owned(), file.to_owned());
    }
}

fn override_name(name: &str) -> bool {
    name.strip_prefix("config.")
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(_, ext)| ext.starts_with('y') && ext.ends_with("ml"))
}

fn reject_merge_keys(mapping: &Hash) -> Result<(), String> {
    if mapping.contains_key(&Yaml::String("<<".to_owned())) {
        return Err("YAML merge keys are unsupported".to_owned());
    }
    Ok(())
}

fn parse(bytes: &[u8]) -> Result<YamlLoader, &'static str> {
    let text = std::str::from_utf8(bytes).map_err(|_| INVALID_YAML)?;
    let mut parser = Parser::new_from_str(text);
    let mut loader = YamlLoader::default();
    let mut depth = 0;
    let mut documents = 0;
    for _ in 0..MAX_YAML_EVENTS {
        // Parser errors can include values from the configuration file.
        let (event, position) = parser.next_token().map_err(|_| INVALID_YAML)?;
        match event {
            Event::StreamEnd => {
                // A loader error, such as a duplicate key, prevents the document from being emitted.
                return (loader.documents().len() == documents)
                    .then_some(loader)
                    .ok_or(INVALID_YAML);
            }
            Event::DocumentStart => {
                documents += 1;
                if documents > 1 {
                    return Err(INVALID_YAML);
                }
            }
            Event::Alias(_) => return Err(INVALID_YAML),
            Event::SequenceStart(..) | Event::MappingStart(..) => {
                depth += 1;
                if depth > MAX_YAML_DEPTH {
                    return Err(INVALID_YAML);
                }
            }
            Event::SequenceEnd | Event::MappingEnd => depth -= 1,
            _ => {}
        }
        loader.on_event(normalize_event(event)?, position);
    }
    Err(INVALID_YAML)
}

fn normalize_event(event: Event) -> Result<Event, &'static str> {
    // Aliases are rejected, so the loader need not retain copies of anchored values.
    Ok(match event {
        Event::Scalar(text, _, _, Some(tag)) => explicit_scalar(text, tag)?,
        Event::Scalar(text, style, _, None) => Event::Scalar(text, style, 0, None),
        Event::MappingStart(_, tag) => {
            validate_collection_tag(tag.as_ref(), "map")?;
            Event::MappingStart(0, None)
        }
        Event::SequenceStart(_, tag) => {
            validate_collection_tag(tag.as_ref(), "seq")?;
            Event::SequenceStart(0, None)
        }
        other => other,
    })
}

fn explicit_scalar(text: String, tag: Tag) -> Result<Event, &'static str> {
    let text = match core_tag(&tag)? {
        "str" => text,
        "bool" => {
            Yaml::from_str(&text).as_bool().ok_or(INVALID_YAML)?;
            text
        }
        "int" => Yaml::from_str(&text)
            .as_i64()
            .ok_or(INVALID_YAML)?
            .to_string(),
        "float" => {
            Yaml::Real(text.clone()).as_f64().ok_or(INVALID_YAML)?;
            text
        }
        "null" if matches!(text.as_str(), "" | "~" | "null" | "Null" | "NULL") => "null".to_owned(),
        _ => return Err(INVALID_YAML),
    };
    // The loader applies explicit scalar tags to plain-style events. The parser
    // has already decoded the text, so its original quoting is irrelevant here.
    Ok(Event::Scalar(text, TScalarStyle::Plain, 0, Some(tag)))
}

fn validate_collection_tag(tag: Option<&Tag>, expected: &str) -> Result<(), &'static str> {
    if let Some(tag) = tag
        && core_tag(tag)? != expected
    {
        return Err(INVALID_YAML);
    }
    Ok(())
}

fn core_tag(tag: &Tag) -> Result<&str, &'static str> {
    (tag.handle == CORE_TAG)
        .then_some(tag.suffix.as_str())
        .ok_or(INVALID_YAML)
}
