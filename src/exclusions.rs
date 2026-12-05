use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::Value;

use crate::{
    discovery,
    index::Index,
    project::{Project, Settings},
    protocol::Cancellation,
};

use self::policy::{Entry, Skipped, cache_directories, normalize};

mod policy;

pub(crate) use policy::{PROTECTED, Policy, Scope};
pub(crate) const MAX_PATHS: usize = policy::MAX_PATHS;
pub(crate) const MAX_MANAGED_PATHS: usize = policy::MAX_MANAGED_PATHS;

const INVALID_ROOT: &str = "Error: Magento installation path is not configured or is invalid. Configure a valid Magento path before exclusions can be applied.";

pub(crate) fn policy(settings: &Settings) -> Policy {
    let active = settings.enabled && settings.exclude_generated_files && !settings.exclusions_reset;
    Policy {
        active,
        additional: if active {
            settings.additional_excluded_paths.clone()
        } else {
            Vec::new()
        },
    }
}

pub(crate) fn resolve_scope(project: &Path, root: &Path, policy: &Policy) -> Scope {
    let caches = if policy.active {
        cache_directories(project, root).0
    } else {
        Vec::new()
    };
    policy.scope(project, root, &caches)
}

fn root(project: &Project, settings: &Settings) -> Option<PathBuf> {
    settings
        .magento_path
        .as_deref()
        .and_then(|path| discovery::resolve_root(&project.path, path).ok())
}

fn plan(
    project: &Project,
    root: Option<&Path>,
    policy: &Policy,
    nested_caches: &[String],
) -> Scope {
    match root {
        Some(root) => policy.scope(&project.path, root, nested_caches),
        None => Scope::default(),
    }
}

pub(crate) fn status(project: &Project) -> String {
    let settings = match project.load() {
        Ok(settings) => settings,
        Err(error) => return format!("Error: Could not read Magento settings. {error}"),
    };
    let Some(root) = root(project, &settings) else {
        let path = settings.magento_path.as_deref().map_or_else(
            || "not configured".to_owned(),
            |path| format!("invalid ({})", path.display()),
        );
        return format!(
            "Exclusions cannot be applied: Magento installation path is {path}. Configure a valid Magento path before managing indexing exclusions."
        );
    };
    let policy = policy(&settings);
    let (caches, skipped) = if policy.active {
        cache_directories(&project.path, &root)
    } else {
        (Vec::new(), Vec::new())
    };
    let mut scope = plan(project, Some(&root), &policy, &caches);
    scope.skipped.extend(skipped);
    let additional = if settings.additional_excluded_paths.is_empty() {
        "(none)".to_owned()
    } else {
        settings.additional_excluded_paths.join(", ")
    };
    let mut lines = vec![
        "Magento Indexing Exclusions Status".to_owned(),
        format!("Magento integration enabled: {}", yes_no(settings.enabled)),
        format!(
            "Exclusion setting enabled: {}",
            if settings.exclude_generated_files {
                "yes"
            } else {
                "no (opt-out)"
            }
        ),
        format!("Configured Magento path: {}", root.display()),
        format!("Additional project-relative paths: {additional}"),
    ];
    if settings.exclusions_reset {
        lines.push("Managed exclusions were reset.".into());
    }
    lines.push(String::new());
    lines.push(format!(
        "Effective Excluded Paths ({}):",
        scope.entries.len()
    ));
    if scope.entries.is_empty() {
        lines.push("  (none)".into());
    } else {
        lines.extend(scope.entries.iter().map(present_entry));
    }
    if !scope.skipped.is_empty() {
        lines.push(String::new());
        lines.push(format!("Skipped Candidates ({}):", scope.skipped.len()));
        lines.extend(scope.skipped.iter().map(present_skip));
    }
    lines.push(String::new());
    lines.push(format!(
        "Managed Exclusions: {} folder URL(s)",
        managed_paths(&scope, &settings).len()
    ));
    let refresh_pending = settings.enabled
        && !project
            .index_database(&root)
            .and_then(|database| {
                Index::has_committed_scope(&database, &scope.fingerprint(&policy)?)
            })
            .unwrap_or(false);
    lines.push(pending_line(refresh_pending));
    lines.join("\n")
}

pub(crate) fn configure(project: &mut Project, args: &Value, cancelled: &Cancellation) -> String {
    let action = args["action"].as_str().unwrap_or("apply");
    let action = action.trim().to_ascii_lowercase();
    let preview = matches!(action.as_str(), "preview" | "status");
    let reset = action == "reset";
    if !preview && !reset && !matches!(action.as_str(), "apply" | "update") {
        return format!(
            "Unknown action \"{action}\". Supported actions are \"apply\", \"update\", \"reset\", and \"preview\"."
        );
    }
    let lock = if preview {
        None
    } else {
        match project.settings_lock() {
            Ok(lock) => Some(lock),
            Err(error) => return format!("Error: Could not lock Magento settings. {error}"),
        }
    };
    let before = match project.load() {
        Ok(settings) => settings,
        Err(error) => return format!("Error: Could not read Magento settings. {error}"),
    };
    let root = root(project, &before);
    let mut after = before.clone();
    let mut skipped = Vec::new();
    after.exclusions_reset = reset;
    if reset {
        after.exclude_generated_files = true;
        after.additional_excluded_paths.clear();
    } else {
        if let Some(enabled) = args["enabled"].as_bool() {
            after.exclude_generated_files = enabled;
        }
        if after.exclude_generated_files && root.is_none() {
            return INVALID_ROOT.into();
        }
        if let Some(paths) = args["additionalPaths"].as_array() {
            if paths.len() > MAX_PATHS {
                return format!(
                    "Error: At most {MAX_PATHS} additional exclusion paths are supported."
                );
            }
            let mut seen = BTreeSet::new();
            after.additional_excluded_paths.clear();
            for path in paths.iter().filter_map(Value::as_str) {
                match normalize(path) {
                    Ok(path) if seen.insert(path.clone()) => {
                        after.additional_excluded_paths.push(path)
                    }
                    Ok(_) => {}
                    Err(reason) => skipped.push(Skipped::new(path, reason)),
                }
            }
        }
    }
    let previous_policy = policy(&before);
    let proposed_policy = policy(&after);
    let (caches, cache_skipped) = root
        .as_deref()
        .filter(|_| previous_policy.active || proposed_policy.active)
        .map_or_else(
            || (Vec::new(), Vec::new()),
            |root| cache_directories(&project.path, root),
        );
    let current = plan(project, root.as_deref(), &previous_policy, &caches);
    let mut proposed = plan(project, root.as_deref(), &proposed_policy, &caches);
    proposed.skipped.extend(cache_skipped);
    proposed.skipped.extend(skipped);
    let current_paths = managed_paths(&current, &before);
    let changes = Delta::new(&current_paths, &proposed);
    if preview {
        return format_preview(&after, &proposed, &changes);
    }
    if cancelled.is_cancelled() {
        return "Error: Indexing exclusion change cancelled.".into();
    }
    after.managed_exclusion_paths = proposed
        .entries
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    if after != before
        && let Err(error) = after
            .advance_revision()
            .and_then(|()| project.store_settings(&after))
    {
        return format!("Error: Could not persist Magento indexing exclusions. {error}");
    }
    drop(lock);

    let refresh = refresh(
        project,
        root.as_deref(),
        after.enabled,
        proposed_policy,
        cancelled,
    );
    let pending = !matches!(refresh, Ok(true));
    let mut lines = if reset {
        let mut lines = vec![
            "Magento Indexing Exclusions Reset".to_owned(),
            "Result: success".to_owned(),
            format!("Removed managed exclusions: {}", changes.removed.len()),
        ];
        lines.extend(
            changes
                .removed
                .iter()
                .map(|path| format!("  - {}", path.display())),
        );
        lines
    } else {
        format_apply(&action, &after, &proposed, &changes)
    };
    lines.push(pending_line(pending));
    if let Err(error) = refresh {
        lines.push(format!("Index refresh: {error}"));
    }
    lines.join("\n")
}

fn refresh(
    project: &mut Project,
    root: Option<&Path>,
    enabled: bool,
    policy: Policy,
    cancelled: &Cancellation,
) -> anyhow::Result<bool> {
    let Some(root) = root.filter(|_| enabled) else {
        project.index = None;
        return Ok(true);
    };
    if cancelled.is_cancelled() {
        return Ok(false);
    }
    let had_writer = project
        .index
        .as_ref()
        .is_some_and(|index| index.root() == root);
    let result = project
        .index(root, policy)
        .and_then(|index| index.ensure_fresh(Duration::from_secs(5)));
    if !had_writer {
        project.index = None;
    }
    result
}

fn managed_paths<'a>(scope: &'a Scope, settings: &'a Settings) -> Vec<&'a Path> {
    let mut paths = scope
        .entries
        .iter()
        .map(|entry| entry.path.as_path())
        .collect::<Vec<_>>();
    for path in &settings.managed_exclusion_paths {
        if !paths.contains(&path.as_path()) {
            paths.push(path.as_path());
        }
    }
    paths
}

struct Delta<'a> {
    added: Vec<&'a Path>,
    removed: Vec<&'a Path>,
    unchanged: Vec<&'a Path>,
}

impl<'a> Delta<'a> {
    fn new(current: &[&'a Path], proposed: &'a Scope) -> Self {
        let current_paths = current.iter().copied().collect::<BTreeSet<_>>();
        let proposed_paths = proposed
            .entries
            .iter()
            .map(|entry| entry.path.as_path())
            .collect::<BTreeSet<_>>();
        let (unchanged, added) = proposed
            .entries
            .iter()
            .map(|entry| entry.path.as_path())
            .partition(|path| current_paths.contains(path));
        let removed = current
            .iter()
            .copied()
            .filter(|path| !proposed_paths.contains(path))
            .collect();
        Self {
            added,
            removed,
            unchanged,
        }
    }
}

fn format_preview(settings: &Settings, proposed: &Scope, changes: &Delta<'_>) -> String {
    let message = if !settings.enabled {
        "Magento integration is disabled for this project.".to_owned()
    } else if !settings.exclude_generated_files {
        "Indexing exclusions are disabled.".to_owned()
    } else {
        format!("Ready to apply {} exclusion(s).", proposed.entries.len())
    };
    let mut lines = vec![
        "Magento Indexing Exclusions Preview (no changes applied)".into(),
        format!("Status: {message}"),
        format!(
            "Exclusion setting: {}",
            if settings.exclude_generated_files {
                "enabled"
            } else {
                "disabled"
            }
        ),
        format!("Resolved paths to exclude ({}):", proposed.entries.len()),
    ];
    lines.extend(proposed.entries.iter().map(present_entry));
    if !proposed.skipped.is_empty() {
        lines.push("Skipped entries:".into());
        lines.extend(proposed.skipped.iter().map(present_skip));
    }
    lines.push(format!("URLs to add: {}", changes.added.len()));
    lines.push(format!("URLs to remove: {}", changes.removed.len()));
    lines.join("\n")
}

fn format_apply(
    action: &str,
    settings: &Settings,
    proposed: &Scope,
    changes: &Delta<'_>,
) -> Vec<String> {
    let action = if action == "apply" { "Apply" } else { "Update" };
    let message = if !settings.enabled {
        "Magento integration is disabled. Managed exclusions removed."
    } else if !settings.exclude_generated_files {
        "Indexing exclusions are disabled. Managed exclusions removed."
    } else {
        "Exclusions applied successfully."
    };
    let mut lines = vec![
        format!("Magento Indexing Exclusions {action}"),
        "Result: success".into(),
        format!("Message: {message}"),
    ];
    for (label, paths, marker) in [
        ("Added", &changes.added, '+'),
        ("Removed", &changes.removed, '-'),
        ("Unchanged", &changes.unchanged, '='),
    ] {
        if label == "Unchanged" && paths.is_empty() {
            continue;
        }
        lines.push(format!("{label} exclusions ({}):", paths.len()));
        if paths.is_empty() {
            lines.push("  (none)".into());
        } else {
            lines.extend(
                paths
                    .iter()
                    .map(|path| format!("  {marker} {}", path.display())),
            );
        }
    }
    if !proposed.skipped.is_empty() {
        lines.push(format!("Skipped candidates ({}):", proposed.skipped.len()));
        lines.extend(proposed.skipped.iter().map(present_skip));
    }
    lines.push(format!(
        "Resolved effective exclusions ({}):",
        proposed.entries.len()
    ));
    lines.extend(
        proposed
            .entries
            .iter()
            .map(|entry| format!("  • {} — {}", entry.relative, entry.reason)),
    );
    lines
}

fn present_entry(entry: &Entry) -> String {
    let presence = if entry.exists {
        "exists"
    } else {
        "absent (monitored)"
    };
    format!("  • {} — {} [{presence}]", entry.relative, entry.reason)
}

fn present_skip(skipped: &Skipped) -> String {
    format!("  • {} ({})", skipped.path, skipped.reason)
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn pending_line(pending: bool) -> String {
    format!("Pending index refresh: {}", yes_no(pending))
}
