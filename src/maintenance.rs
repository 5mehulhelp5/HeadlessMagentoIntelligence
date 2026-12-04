use std::path::PathBuf;

use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    discovery,
    probe::{Failure, check_cancelled},
    project::Project,
    protocol::Cancellation,
};

use self::runtime::Runtime;

mod runtime;
mod setup;
mod sources;
mod verify;

pub(crate) const DESCRIPTION: &str = "Check Magento maintenance: composer_install, ece_patches, setup_upgrade, cache_clean. check reads file evidence; verify explicitly runs bounded diagnostic probes in the selected runtime. Pass checkIds, changedFiles relative to the Magento root (including deletions), newlyEnabledModules from the module-list diff, and devMode=dev or no-dev. Suggested commands are never run.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    Composer,
    Patches,
    Setup,
    Cache,
}

const CHECKS: [Check; 4] = [Check::Composer, Check::Patches, Check::Setup, Check::Cache];

impl Check {
    fn id(self) -> &'static str {
        match self {
            Self::Composer => "composer_install",
            Self::Patches => "ece_patches",
            Self::Setup => "setup_upgrade",
            Self::Cache => "cache_clean",
        }
    }

    fn blocks(self) -> Option<&'static str> {
        match self {
            Self::Composer => Some("blocked_by_composer"),
            Self::Patches => Some("blocked_by_patches"),
            Self::Setup => Some("blocked_by_setup"),
            Self::Cache => None,
        }
    }
}

struct Request<'a> {
    verify: bool,
    dev: bool,
    checks: Vec<Check>,
    paths: Vec<&'a str>,
    modules: Vec<&'a str>,
}

impl<'a> Request<'a> {
    fn parse(args: &'a Value) -> Option<Self> {
        let verify = match args["mode"].as_str().unwrap_or("check") {
            "check" => false,
            "verify" => true,
            _ => return None,
        };
        let dev = match args["devMode"].as_str().unwrap_or("dev") {
            "dev" => true,
            "no-dev" => false,
            _ => return None,
        };
        let strings = |key| -> Vec<&'a str> {
            args[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        };
        let ids = strings("checkIds");
        let mut paths = strings("changedFiles");
        let mut modules = strings("newlyEnabledModules");
        if ids
            .iter()
            .any(|id| !CHECKS.iter().any(|check| check.id() == *id))
            || paths.len() > 512
            || modules.len() > 512
            || paths.iter().any(|path| !sources::valid_path(path))
            || modules.iter().any(|name| !sources::valid_module(name))
        {
            return None;
        }
        paths.sort_unstable();
        paths.dedup();
        modules.sort_unstable();
        modules.dedup();
        let checks = CHECKS
            .into_iter()
            .filter(|check| ids.is_empty() || ids.contains(&check.id()))
            .collect();
        Some(Self {
            verify,
            dev,
            checks,
            paths,
            modules,
        })
    }
}

#[derive(Serialize)]
struct Suggestion {
    argv: Vec<String>,
    cwd: PathBuf,
}

struct Finding {
    reason: &'static str,
    status: &'static str,
    item: String,
    evidence: String,
    action: &'static str,
    complete: bool,
    command: Option<Suggestion>,
    module: Option<String>,
    patch: Option<&'static str>,
    cloud: Option<String>,
}

impl Finding {
    fn new(
        reason: &'static str,
        status: &'static str,
        item: impl Into<String>,
        evidence: impl Into<String>,
        action: &'static str,
    ) -> Self {
        Self {
            reason,
            status,
            item: item.into(),
            evidence: evidence.into(),
            action,
            complete: !matches!(status, "unknown" | "advisory"),
            command: None,
            module: None,
            patch: None,
            cloud: None,
        }
    }

    fn with_command(mut self, command: Option<Suggestion>) -> Self {
        self.command = command;
        self
    }

    fn with_module(mut self, module: Option<String>) -> Self {
        self.module = module;
        self
    }

    fn complete(mut self) -> Self {
        self.complete = true;
        self
    }

    fn report(self, check: Check, runtime: &str) -> Value {
        let environment = self.cloud.as_ref().map_or_else(
            || runtime.to_owned(),
            |cloud| format!("{cloud} ({runtime})"),
        );
        let mut row = json!({
            "checkId":check.id(),"reasonId":self.reason,"status":self.status,"item":self.item,
            "evidence":self.evidence,"environment":environment,"complete":self.complete,"nextAction":self.action
        });
        if let Some(command) = self.command {
            row["suggestedCommand"] = json!(command);
        }
        if let Some(module) = self.module {
            row["module"] = json!(module);
        }
        if let Some(patch) = self.patch {
            row["patchStatus"] = json!(patch);
        }
        row
    }
}

#[derive(Default)]
pub(crate) struct Service {
    sources: sources::ModuleLists,
}

impl Service {
    pub(crate) fn execute(
        &mut self,
        project: &Project,
        args: &Value,
        cancelled: &Cancellation,
    ) -> Value {
        self.run(project, args, cancelled)
            .unwrap_or_else(|failure| {
                json!({
                    "status":failure.status,"complete":false,"message":failure.message,"findings":[]
                })
            })
    }

    fn run(
        &mut self,
        project: &Project,
        args: &Value,
        cancelled: &Cancellation,
    ) -> Result<Value, Failure> {
        check_cancelled(cancelled)?;
        let settings = project
            .load()
            .map_err(|error| Failure::new("invalid_configuration", error.to_string()))?;
        let root = settings
            .magento_path
            .filter(|_| settings.enabled)
            .ok_or_else(|| {
                Failure::new(
                    "invalid_configuration",
                    "Configure and enable Magento integration first.",
                )
            })?;
        let root = discovery::resolve_root(&project.path, &root)
            .map_err(|error| Failure::new("invalid_configuration", error.to_string()))?;
        let request =
            Request::parse(args).ok_or_else(|| Failure::new("invalid_request", DESCRIPTION))?;
        let mut runtime = Runtime::discover(
            &project.path,
            &root,
            &settings.cli_tool_candidates,
            cancelled,
        );
        let label = runtime.label();
        let mut findings = Vec::new();
        let mut blocked = None;
        for check in request.checks.iter().copied() {
            check_cancelled(cancelled)?;
            let rows = if let Some(reason) = blocked {
                vec![Finding::new(
                    reason,
                    "unknown",
                    check.id(),
                    "An earlier maintenance finding needs attention.",
                    "Resolve it and verify again against the resulting code and caches.",
                )]
            } else {
                self.evaluate(check, &request, &mut runtime)
            };
            check_cancelled(cancelled)?;
            if request.verify
                && blocked.is_none()
                && rows
                    .iter()
                    .any(|row| matches!(row.status, "unknown" | "required" | "advisory"))
            {
                blocked = check.blocks();
            }
            let count = rows.len();
            findings.extend(
                rows.into_iter()
                    .take(500)
                    .map(|row| row.report(check, &label)),
            );
            if count > 500 {
                findings.push(
                    Finding::new(
                        "findings_truncated",
                        "unknown",
                        check.id(),
                        format!("Returned 500 of {count} findings."),
                        "Inspect the underlying tool output.",
                    )
                    .report(check, &label),
                );
            }
        }
        Ok(json!({
            "status":"ok","mode":if request.verify {"verify"} else {"check"},
            "scope":if request.verify {"selected_runtime"} else {"file_evidence"},
            "checks":CHECKS.map(Check::id),"environment":label,
            "complete":findings.iter().all(|finding| finding["complete"] == true),"findings":findings
        }))
    }

    fn evaluate(
        &mut self,
        check: Check,
        request: &Request<'_>,
        runtime: &mut Runtime<'_>,
    ) -> Vec<Finding> {
        let sources = match self
            .sources
            .find(check, runtime, &request.paths, &request.modules)
        {
            Ok(sources) => sources,
            Err(_) => {
                return vec![Finding::new(
                    "file_unreadable",
                    "unknown",
                    check.id(),
                    "Could not read file evidence.",
                    "Check file access and retry.",
                )];
            }
        };
        if !request.verify {
            return if sources.is_empty() {
                vec![Finding::new(
                    "no_file_signal",
                    "not_applicable",
                    check.id(),
                    "No supplied change triggers this check.",
                    "Use verify for an observation of the current runtime.",
                )]
            } else {
                sources
            };
        }
        let observations = match check {
            Check::Composer => verify::composer(runtime, request.dev),
            Check::Patches => verify::patches(runtime),
            Check::Setup => setup::verify(runtime),
            Check::Cache => verify::cache(runtime),
        };
        let mut observations = observations.unwrap_or_else(|failure| {
            vec![Finding::new(
                failure.status,
                "unknown",
                check.id(),
                failure.message,
                "Inspect the selected runtime and retry verification.",
            )]
        });
        if check == Check::Cache {
            let invalidated = observations
                .iter()
                .filter(|row| row.reason == "cache_invalidated")
                .map(|row| row.item.as_str())
                .collect::<std::collections::BTreeSet<_>>();
            let extra = sources
                .into_iter()
                .filter(|row| !invalidated.contains(row.item.as_str()))
                .collect::<Vec<_>>();
            if !extra.is_empty() {
                observations.retain(|row| row.reason != "no_invalidations");
                observations.extend(extra);
            }
        } else if check == Check::Setup {
            let enablement = sources
                .into_iter()
                .filter(|row| matches!(row.reason, "module_enabled" | "module_list_changed"))
                .collect::<Vec<_>>();
            if !enablement.is_empty() {
                observations.retain(|row| row.reason != "validators_current");
                observations.extend(enablement);
            }
        }
        observations
    }
}
