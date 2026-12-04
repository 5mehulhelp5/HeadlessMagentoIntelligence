use std::{
    collections::BTreeSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

const DEFAULTS: [(&str, &str); 9] = [
    (".cache", "Local tool cache"),
    ("var/cache", "Magento application cache"),
    ("var/page_cache", "Full page cache"),
    (
        "var/view_preprocessed",
        "Preprocessed view templates and assets",
    ),
    ("var/log", "Application logs"),
    ("var/report", "Crash reports"),
    ("var/session", "File-based session storage"),
    (
        "generated/metadata",
        "Compiled dependency injection metadata",
    ),
    (
        "pub/static",
        "Deployed static view files and frontend assets",
    ),
];
const PROTECTED: &[&str] = &[
    "app/code",
    "app/design",
    "app/etc",
    "vendor",
    "lib/web",
    "generated/code",
    "dev/tests",
];
const ADDITIONAL: &str = "User-configured project output directory";
const MAX_SCAN_ENTRIES: usize = 250_000;
const MAX_DISCOVERED_CACHES: usize = 1024;
pub(super) const MAX_PATHS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Policy {
    pub(super) active: bool,
    pub(super) additional: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            active: true,
            additional: Vec::new(),
        }
    }
}

impl Policy {
    pub(crate) fn scope(&self, project: &Path, magento: &Path, nested_caches: &[String]) -> Scope {
        let mut scope = Scope {
            active: self.active,
            ..Scope::default()
        };
        if !self.active {
            return scope;
        }
        let mut seen = BTreeSet::new();
        let mut add = |scope: &mut Scope, path: PathBuf, relative: &str, reason, cache| {
            if seen.insert(path.clone()) {
                match validate(project, magento, &path, cache) {
                    Ok(exists) => scope.entries.push(Entry {
                        path,
                        relative: relative.into(),
                        reason,
                        exists,
                    }),
                    Err(reason) => scope
                        .skipped
                        .push(Skipped::new(path.display().to_string(), reason)),
                }
            }
        };
        for (relative, reason) in DEFAULTS {
            add(
                &mut scope,
                magento.join(relative),
                relative,
                reason,
                relative == ".cache",
            );
        }
        for relative in nested_caches {
            add(
                &mut scope,
                magento.join(relative),
                relative,
                "Local tool cache",
                true,
            );
        }
        for raw in &self.additional {
            match normalize(raw) {
                Ok(relative) => add(
                    &mut scope,
                    project.join(&relative),
                    &relative,
                    ADDITIONAL,
                    false,
                ),
                Err(reason) => scope.skipped.push(Skipped::new(raw, reason)),
            }
        }
        scope
    }
}

#[derive(Default)]
pub(crate) struct Scope {
    active: bool,
    pub(super) entries: Vec<Entry>,
    pub(super) skipped: Vec<Skipped>,
}

pub(super) struct Entry {
    pub(super) path: PathBuf,
    pub(super) relative: String,
    pub(super) reason: &'static str,
    pub(super) exists: bool,
}

pub(super) struct Skipped {
    pub(super) path: String,
    pub(super) reason: String,
}

impl Skipped {
    pub(super) fn new(path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            reason: reason.into(),
        }
    }
}

impl Scope {
    pub(crate) fn excludes(&self, magento: &Path, path: &Path, canonical: &Path) -> bool {
        self.active
            && (self
                .entries
                .iter()
                .any(|entry| path.starts_with(&entry.path) || canonical.starts_with(&entry.path))
                || under_local_cache(magento, path)
                || under_local_cache(magento, canonical))
    }
}

pub(super) fn normalize(raw: &str) -> Result<String, &'static str> {
    let path = raw.trim().replace('\\', "/");
    if path.len() > 1024 || path.chars().any(char::is_control) {
        return Err("Invalid project-relative path");
    }
    if path.starts_with('/')
        || path.as_bytes().get(1) == Some(&b':')
        || path.split('/').any(|part| part == "..")
    {
        return Err("Use a project-relative path without parent traversal");
    }
    let parts = path
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect::<Vec<_>>();
    if parts.is_empty() {
        return Err("Matches root directory");
    }
    Ok(parts.join("/"))
}

fn validate(project: &Path, magento: &Path, path: &Path, cache: bool) -> Result<bool, String> {
    validate_scope(project, magento, path, cache, false)?;
    let (canonical, exists) = canonical_candidate(project, path)?;
    if canonical != path {
        validate_scope(project, magento, &canonical, false, true)?;
    }
    Ok(exists)
}

fn validate_scope(
    project: &Path,
    magento: &Path,
    path: &Path,
    cache: bool,
    canonical: bool,
) -> Result<(), String> {
    if path == magento || path == project {
        return Err(if canonical {
            "Symlink target matches root directory"
        } else {
            "Matches root directory"
        }
        .into());
    }
    if magento.starts_with(path) {
        let reason = if canonical {
            "Symlink target is parent of Magento root"
        } else {
            "Cannot exclude parent of Magento root"
        };
        return Err(format!("{reason}: {}", magento.display()));
    }
    if !path.starts_with(project) {
        return Err(if canonical {
            "Symlink target is outside project scope"
        } else {
            "Resolved path is outside project or Magento root"
        }
        .into());
    }
    for directory in PROTECTED {
        let protected = magento.join(directory);
        if !cache && path.starts_with(&protected) {
            let reason = if canonical {
                "Symlink points to protected source directory"
            } else {
                "Matches protected source directory"
            };
            return Err(format!("{reason}: {directory}"));
        }
        if protected.starts_with(path) && protected != path {
            let reason = if canonical {
                "Symlink target is parent of protected directory"
            } else {
                "Cannot exclude parent of protected directory"
            };
            return Err(format!("{reason}: {directory}"));
        }
    }
    Ok(())
}

fn canonical_candidate(project: &Path, path: &Path) -> Result<(PathBuf, bool), String> {
    for ancestor in path
        .ancestors()
        .take_while(|ancestor| ancestor.starts_with(project))
    {
        match ancestor.symlink_metadata() {
            Ok(_) => {
                let canonical = ancestor
                    .canonicalize()
                    .map_err(|_| "Cannot resolve directory or symlink target")?;
                if !canonical.starts_with(project) {
                    return Err("Symlink target is outside project scope".into());
                }
                if !canonical.is_dir() {
                    return Err("Exclusion rules apply to directories only".into());
                }
                let suffix = path
                    .strip_prefix(ancestor)
                    .expect("ancestor of exclusion candidate");
                return Ok((
                    if suffix.as_os_str().is_empty() {
                        canonical
                    } else {
                        canonical.join(suffix)
                    },
                    ancestor == path,
                ));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err("Cannot inspect directory or symlink target".into()),
        }
    }
    Err("Cannot resolve project directory".into())
}

fn under_local_cache(magento: &Path, path: &Path) -> bool {
    path.ancestors()
        .take_while(|ancestor| *ancestor != magento && ancestor.starts_with(magento))
        .any(|ancestor| {
            ancestor.file_name().is_some_and(|name| name == ".cache")
                && ancestor
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_dir())
        })
}

pub(super) fn cache_directories(magento: &Path) -> (Vec<String>, Vec<Skipped>) {
    let mut pending = vec![magento.to_owned()];
    let mut caches = BTreeSet::new();
    let mut skipped = Vec::new();
    let mut visited = 0;
    'scan: while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            if skipped.len() < MAX_DISCOVERED_CACHES {
                skipped.push(Skipped::new(
                    directory.display().to_string(),
                    "Could not list nested cache directories",
                ));
            }
            continue;
        };
        for entry in entries {
            visited += 1;
            if visited > MAX_SCAN_ENTRIES || caches.len() >= MAX_DISCOVERED_CACHES {
                skipped.push(Skipped::new(
                    magento.display().to_string(),
                    "Nested cache listing reached its discovery limit",
                ));
                break 'scan;
            }
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(magento).ok().and_then(Path::to_str);
            if relative.is_some_and(|relative| DEFAULTS.iter().any(|(rule, _)| *rule == relative))
                || entry.file_name() == ".git"
                || entry.file_name() == ".idea"
            {
                continue;
            }
            if entry.file_name() == ".cache" {
                if let Some(relative) = relative {
                    caches.insert(relative.into());
                }
            } else {
                pending.push(path);
            }
        }
    }
    (caches.into_iter().collect(), skipped)
}
