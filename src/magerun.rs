use std::{
    collections::{BTreeMap, VecDeque},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::{
    cli_environment::{self, is_magerun},
    discovery,
    project::Project,
};

use self::runtime::{Candidate, Fingerprint, Plan};

mod process;
mod runtime;

const CACHE_AGE: Duration = Duration::from_secs(300);
const PROBE_FLAGS: &[&str] = &["--no-ansi", "--no-interaction"];
const MCP_COMMANDS: &[&str] = &["mcp:server:start", "magerun:mcp:server"];
const SKILL: &str = "Call magento_skills to check the bundled magento-magerun skill. Verify the runtime before use.";

#[derive(Debug)]
struct Failure {
    status: &'static str,
    message: String,
}

impl Failure {
    fn new(status: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn unavailable() -> Self {
        Self::new(
            "runtime_unavailable",
            "The selected runtime could not complete its metadata probe.",
        )
    }

    fn apply(self, reply: &mut Value) {
        reply["status"] = json!(self.status);
        reply["message"] = json!(self.message);
    }
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<(), Failure> {
    if cancelled.load(Ordering::Relaxed) {
        Err(Failure::new(
            "cancelled",
            "The metadata request was cancelled.",
        ))
    } else {
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Service {
    cache: Option<Snapshot>,
}

impl Service {
    pub(crate) fn execute(
        &mut self,
        project: &Project,
        args: &Value,
        cancelled: &AtomicBool,
    ) -> Value {
        if args["mode"] == "help" {
            return json!({
                "tool":"magento_magerun",
                "modes":{
                    "status":"Read detected wrappers and cached metadata without launching a process.",
                    "commands":"List installed commands with optional search, offset, and limit (1–100).",
                    "command_help":"Read metadata for one exact installed command or alias.",
                    "mcp_config":"Generate native MCP settings with optional include and exclude patterns."
                },
                "cache":"Metadata expires after five minutes. Pass refresh=true to discard it.",
                "runtime":"Probes use the selected project-local wrapper or a running DDEV project."
            });
        }
        let mut reply = json!({});
        if let Err(failure) = self.query(project, args, cancelled, &mut reply) {
            failure.apply(&mut reply);
        }
        reply
    }

    fn query(
        &mut self,
        project: &Project,
        args: &Value,
        cancelled: &AtomicBool,
        reply: &mut Value,
    ) -> Result<(), Failure> {
        check_cancelled(cancelled)?;
        let request = Request::parse(args)?;
        if request.refresh {
            self.cache = None;
        }
        let settings = project
            .load()
            .map_err(|error| Failure::new("invalid_configuration", error.to_string()))?;
        if !settings.enabled {
            self.cache = None;
            return Err(Failure::new(
                "disabled",
                "Enable Magento with configure_magento_project.",
            ));
        }
        let root = settings
            .magento_path
            .ok_or_else(|| Failure::new("unconfigured", "Configure the Magento root first."))?;
        let root = discovery::resolve_root(&project.path, &root)
            .map_err(|error| Failure::new("invalid_configuration", error.to_string()))?;
        let environment =
            cli_environment::discover(&project.path, &root, &settings.cli_tool_candidates);
        let mut candidates = environment
            .wrappers
            .iter()
            .filter(|wrapper| is_magerun(&wrapper.name))
            .map(Candidate::Local)
            .chain(environment.ddev.as_ref().map(Candidate::Ddev));
        let candidate = candidates.next();
        let search_roots = environment
            .search_roots
            .iter()
            .map(|root| cli_environment::relative(&project.path, root))
            .collect::<Vec<_>>();
        *reply = json!({
            "projectRoot":project.path,"magentoRoot":root,"searchRoots":search_roots,
            "selected":candidate.as_ref().map(Candidate::report),
            "alternatives":candidates.map(|candidate| candidate.report()).collect::<Vec<_>>(),
        });
        let plan = candidate
            .as_ref()
            .ok_or_else(|| Failure::new("not_found", "No Magerun candidate was found."))
            .and_then(|candidate| {
                if matches!(candidate, Candidate::Local(_)) {
                    reply["skillSuggestion"] = json!(SKILL);
                }
                candidate.plan(&project.path, &root)
            });
        if plan.is_err() {
            self.cache = None;
        }
        let plan = plan?;
        reply["invocation"] = plan.report();
        if plan.is_ddev() {
            reply["terminalGuidance"] = plan.terminal_guidance();
        }
        let fingerprint = plan.fingerprint(&project.path, &root);
        if self
            .cache
            .as_ref()
            .is_some_and(|cache| !cache.valid(&fingerprint, Instant::now()))
        {
            self.cache = None;
        }
        if request.mode == Mode::Status {
            reply["status"] = json!(if self.cache.is_some() {
                "cached"
            } else {
                "detected"
            });
            reply["runtimeProbed"] = json!(false);
            reply["metadata"] = self.cache.as_ref().map_or(Value::Null, Snapshot::metadata);
            if self.cache.is_some() {
                verify_candidate(reply);
            }
            return Ok(());
        }

        let mut ddev_checked = false;
        let cached = self.cache.is_some();
        if !cached {
            let snapshot = Snapshot::load(&plan, fingerprint, &mut ddev_checked, cancelled)?;
            self.cache = Some(snapshot);
        }
        let snapshot = self.cache.as_mut().expect("metadata cache was loaded");
        verify_candidate(reply);
        reply["status"] = json!("ok");
        reply["cached"] = json!(cached);
        reply["metadata"] = snapshot.metadata();
        let result = match request.mode {
            Mode::Status => unreachable!(),
            Mode::Commands => {
                snapshot.page(&request, reply);
                Ok(())
            }
            Mode::CommandHelp => snapshot
                .command_help(&plan, request.command, &mut ddev_checked, cancelled)
                .map(|help| reply["command"] = help),
            Mode::McpConfig => {
                snapshot.mcp_config(&plan, &request, &mut ddev_checked, cancelled, reply)
            }
        };
        if result
            .as_ref()
            .is_err_and(|failure| failure.status == "invalid_output")
        {
            self.cache = None;
        }
        result
    }
}

fn verify_candidate(reply: &mut Value) {
    reply["selected"]["family"] = json!("n98-magerun2");
    reply["selected"]["identityVerified"] = json!(true);
    reply["skillSuggestion"] = json!(SKILL);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Status,
    Commands,
    CommandHelp,
    McpConfig,
}

struct Request<'a> {
    mode: Mode,
    command: &'a str,
    search: &'a str,
    offset: u64,
    limit: usize,
    refresh: bool,
    include: &'a str,
    exclude: &'a str,
}

impl<'a> Request<'a> {
    fn parse(args: &'a Value) -> Result<Self, Failure> {
        let string = |key| args[key].as_str().unwrap_or_default();
        let mode = match args["mode"].as_str().unwrap_or("status") {
            "status" => Mode::Status,
            "commands" => Mode::Commands,
            "command_help" => Mode::CommandHelp,
            "mcp_config" => Mode::McpConfig,
            _ => {
                return Err(Failure::new(
                    "invalid_request",
                    "Call mode=help for supported modes.",
                ));
            }
        };
        let offset = args.get("offset").map_or(Some(0), Value::as_u64);
        let limit = args
            .get("limit")
            .map_or(Some(25), Value::as_u64)
            .filter(|limit| (1..=100).contains(limit));
        let search = string("search");
        let (Some(offset), Some(limit)) = (offset, limit.filter(|_| search.chars().count() <= 200))
        else {
            return Err(Failure::new(
                "invalid_request",
                "Use limit 1–100, a nonnegative offset, and at most 200 search characters.",
            ));
        };
        let command = string("command");
        if mode == Mode::CommandHelp && !command_name(command) {
            return Err(Failure::new(
                "invalid_request",
                "Supply one exact command or alias with no arguments.",
            ));
        }
        let (include, exclude) = (string("include"), string("exclude"));
        if [include, exclude].into_iter().any(|filter| {
            filter.len() > 1000
                || !filter
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_:@*?. -".contains(&byte))
        }) {
            return Err(Failure::new(
                "invalid_request",
                "Use space-separated include and exclude patterns of at most 1000 characters.",
            ));
        }
        Ok(Self {
            mode,
            command,
            search,
            offset,
            limit: limit as usize,
            refresh: args["refresh"] == true,
            include: include.trim(),
            exclude: exclude.trim(),
        })
    }
}

fn command_name(name: &str) -> bool {
    name.len() <= 200
        && name
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_:.-".contains(&byte))
}

struct Summary {
    description: String,
    aliases: Vec<String>,
    hidden: bool,
}

struct Snapshot {
    fingerprint: Fingerprint,
    created: Instant,
    checked_at: String,
    version: String,
    commands: BTreeMap<String, Summary>,
    help: VecDeque<(String, Value)>,
}

impl Snapshot {
    fn valid(&self, fingerprint: &Fingerprint, now: Instant) -> bool {
        &self.fingerprint == fingerprint && now.duration_since(self.created) < CACHE_AGE
    }

    fn load(
        plan: &Plan<'_>,
        fingerprint: Fingerprint,
        checked: &mut bool,
        cancelled: &AtomicBool,
    ) -> Result<Self, Failure> {
        plan.check_installation(cancelled)?;
        let version = plan.probe(
            &["--version", PROBE_FLAGS[0], PROBE_FLAGS[1]],
            checked,
            cancelled,
        )?;
        let version = std::str::from_utf8(&version)
            .map_err(|_| invalid_output())?
            .trim();
        if !version.split_whitespace().next().is_some_and(|name| {
            name.eq_ignore_ascii_case("n98-magerun2")
                || name.eq_ignore_ascii_case("n98-magerun2-dev")
        }) {
            return Err(Failure::new(
                "incompatible_tool",
                "The selected runtime did not identify itself as n98-magerun2.",
            ));
        }
        let catalogue = parse_json(&plan.probe(
            &["list", "--format=json", PROBE_FLAGS[0], PROBE_FLAGS[1]],
            checked,
            cancelled,
        )?)?;
        let app = &catalogue["application"];
        if app["name"].as_str().is_some_and(|name| {
            !name.is_empty() && !name.to_ascii_lowercase().starts_with("n98-magerun2")
        }) {
            return Err(Failure::new(
                "incompatible_tool",
                "The command catalogue belongs to a different application.",
            ));
        }
        let commands = catalogue["commands"]
            .as_array()
            .filter(|list| !list.is_empty())
            .ok_or_else(invalid_output)?;
        if commands.len() > 10_000 {
            return Err(Failure::new(
                "output_limit",
                "The command catalogue exceeds 10000 entries.",
            ));
        }
        let mut summaries = BTreeMap::new();
        for (index, item) in commands.iter().enumerate() {
            let name = item["name"]
                .as_str()
                .filter(|name| command_name(name))
                .ok_or_else(|| {
                    Failure::new(
                        "invalid_output",
                        format!("Invalid catalogue field commands[{index}].name."),
                    )
                })?;
            let mut aliases = item["usage"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|alias| *alias != name && command_name(alias))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            aliases.sort();
            aliases.dedup();
            summaries.entry(name.to_owned()).or_insert_with(|| Summary {
                aliases,
                description: item["description"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(1000)
                    .collect(),
                hidden: item["hidden"] == true,
            });
        }
        check_cancelled(cancelled)?;
        Ok(Self {
            fingerprint,
            created: Instant::now(),
            checked_at: utc_now(),
            version: app["version"]
                .as_str()
                .filter(|version| !version.trim().is_empty())
                .unwrap_or(version)
                .chars()
                .take(250)
                .collect(),
            commands: summaries,
            help: VecDeque::new(),
        })
    }

    fn native_command(&self) -> Option<&'static str> {
        MCP_COMMANDS
            .iter()
            .copied()
            .find(|name| self.commands.contains_key(*name))
    }

    fn metadata(&self) -> Value {
        json!({"family":"n98-magerun2","version":self.version,"checkedAt":self.checked_at,
            "commandCount":self.commands.len(),"expiresAfterSeconds":CACHE_AGE.as_secs(),
            "nativeMcpAvailable":self.native_command().is_some()})
    }

    fn page(&self, request: &Request<'_>, reply: &mut Value) {
        let search = request.search.to_lowercase();
        let matches = self
            .commands
            .iter()
            .filter(|(name, summary)| {
                !summary.hidden
                    && (search.trim().is_empty()
                        || name.to_ascii_lowercase().contains(&search)
                        || summary.description.to_lowercase().contains(&search)
                        || summary
                            .aliases
                            .iter()
                            .any(|alias| alias.to_ascii_lowercase().contains(&search)))
            })
            .collect::<Vec<_>>();
        let offset = usize::try_from(request.offset).unwrap_or(usize::MAX);
        let page = matches.iter().skip(offset).take(request.limit).map(|(name, summary)|
            json!({"name":name,"description":summary.description,"aliases":summary.aliases})).collect::<Vec<_>>();
        let next = request.offset.saturating_add(page.len() as u64);
        reply["total"] = json!(matches.len());
        reply["offset"] = json!(request.offset);
        reply["limit"] = json!(request.limit);
        reply["nextOffset"] = json!((next < matches.len() as u64).then_some(next));
        reply["commands"] = json!(page);
    }

    fn command_help(
        &mut self,
        plan: &Plan<'_>,
        name: &str,
        checked: &mut bool,
        cancelled: &AtomicBool,
    ) -> Result<Value, Failure> {
        let name = self
            .commands
            .get_key_value(name)
            .map(|(name, _)| name)
            .or_else(|| {
                self.commands
                    .iter()
                    .find(|(_, summary)| summary.aliases.iter().any(|alias| alias == name))
                    .map(|(name, _)| name)
            })
            .ok_or_else(|| {
                Failure::new(
                    "unknown_command",
                    "The command or alias is absent from the installed catalogue.",
                )
            })?;
        if let Some((_, help)) = self.help.iter().find(|(command, _)| command == name) {
            return Ok(help.clone());
        }
        let bytes = plan.probe(
            &[
                "help",
                name,
                "--format=json",
                PROBE_FLAGS[0],
                PROBE_FLAGS[1],
            ],
            checked,
            cancelled,
        )?;
        let help = parse_json(&bytes)?;
        if help["name"] != *name || !help["definition"].is_object() {
            return Err(Failure::new(
                "invalid_output",
                "Command help does not describe the requested command.",
            ));
        }
        if help.to_string().len() > 131_072 {
            return Err(Failure::new(
                "output_limit",
                "The requested command help exceeds the response limit.",
            ));
        }
        if self.help.len() >= 32 {
            self.help.pop_front();
        }
        self.help.push_back((name.clone(), help.clone()));
        Ok(help)
    }

    fn mcp_config(
        &mut self,
        plan: &Plan<'_>,
        request: &Request<'_>,
        checked: &mut bool,
        cancelled: &AtomicBool,
        reply: &mut Value,
    ) -> Result<(), Failure> {
        let server = self.native_command().ok_or_else(|| {
            Failure::new(
                "native_mcp_unavailable",
                "The installed catalogue has no supported MCP server command.",
            )
        })?;
        let help = self.command_help(plan, server, checked, cancelled)?;
        let options = &help["definition"]["options"];
        let supports =
            |name| options.get(name).is_some() || options.get(format!("--{name}")).is_some();
        if !supports("include") || (!request.exclude.is_empty() && !supports("exclude")) {
            return Err(Failure::new(
                "native_mcp_filtering_unavailable",
                "The installed server does not support the requested command filters.",
            ));
        }
        let defaults;
        let include = if request.include.is_empty() {
            defaults = ["sys:info", "sys:check", "cache:list", "indexer:info"]
                .into_iter()
                .filter(|name| self.commands.contains_key(*name))
                .collect::<Vec<_>>()
                .join(" ");
            if defaults.is_empty() {
                return Err(Failure::new(
                    "invalid_request",
                    "Specify include patterns for the native MCP server.",
                ));
            }
            &defaults
        } else {
            request.include
        };
        let mut args = plan.argv[1..].to_vec();
        args.push(server.into());
        args.extend(PROBE_FLAGS.iter().map(|flag| (*flag).to_owned()));
        args.push(format!("--include={include}"));
        if !request.exclude.is_empty() {
            args.push(format!("--exclude={}", request.exclude));
        }
        reply["serverStarted"] = json!(false);
        reply["configurationWritten"] = json!(false);
        reply["configuration"] = json!({"mcpServers":{"magento-magerun2":{
            "command":plan.argv[0],"args":args,"cwd":plan.cwd,"env":{"NO_COLOR":"1"}
        }}});
        reply["note"] = json!(if plan.is_ddev() {
            "The client must honor cwd and use stdio. Launching the configuration starts the DDEV project when it is not running."
        } else {
            "The client must honor cwd and use stdio. Review the selected commands before enabling it."
        });
        Ok(())
    }
}

fn parse_json(bytes: &[u8]) -> Result<Value, Failure> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| invalid_output())?
        .trim()
        .trim_start_matches('\u{feff}');
    let value: Value = serde_json::from_str(text).map_err(|_| invalid_output())?;
    value
        .is_object()
        .then_some(value)
        .ok_or_else(invalid_output)
}

fn invalid_output() -> Failure {
    Failure::new(
        "invalid_output",
        "Expected one JSON object with the requested command metadata.",
    )
}

#[cfg(unix)]
fn utc_now() -> String {
    use std::time::SystemTime;

    let seconds = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut time = std::mem::MaybeUninit::uninit();
    // gmtime_r writes to the provided storage and returns null on overflow.
    let time = unsafe { libc::gmtime_r(&seconds, time.as_mut_ptr()).as_ref() };
    time.map_or_else(String::new, |time| {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            time.tm_year + 1900,
            time.tm_mon + 1,
            time.tm_mday,
            time.tm_hour,
            time.tm_min,
            time.tm_sec
        )
    })
}

#[cfg(not(unix))]
fn utc_now() -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    use crate::cli_environment;

    use super::*;

    #[test]
    fn cache_expires_at_five_minutes() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(root.join("magerun2.phar"), "<?php").unwrap();
        let env = cli_environment::discover(&root, &root, &[]);
        let candidate = Candidate::Local(&env.wrappers[0]);
        let plan = candidate.plan(&root, &root).unwrap();
        let created = Instant::now();
        let snapshot = Snapshot {
            fingerprint: plan.fingerprint(&root, &root),
            created,
            checked_at: utc_now(),
            version: "fixture".into(),
            commands: BTreeMap::new(),
            help: VecDeque::new(),
        };
        let same_files = plan.fingerprint(&root, &root);
        assert!(snapshot.valid(&same_files, created + CACHE_AGE - Duration::from_nanos(1)));
        assert!(!snapshot.valid(&same_files, created + CACHE_AGE));
    }
}
