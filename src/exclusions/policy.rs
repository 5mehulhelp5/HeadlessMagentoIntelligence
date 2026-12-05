use anyhow::Result;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::discovery::prospective_target;

use std::{
    collections::{BTreeMap, BTreeSet},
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
pub(crate) const PROTECTED: &[&str] = &[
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
pub(super) const MAX_MANAGED_PATHS: usize = MAX_PATHS + MAX_DISCOVERED_CACHES + DEFAULTS.len();

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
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
        let protected = protected_paths(project, magento);
        let mut seen = BTreeSet::new();
        let mut add = |scope: &mut Scope, path: PathBuf, relative: &str, reason, cache| {
            if seen.insert(path.clone()) {
                // A rule can be nested in another excluded directory. Watch
                // its logical path and the aliases used to resolve it anyway.
                scope.track_path(project, &path);
                if let Some(target) = prospective_target(project, &path, |link, target| {
                    scope.track_path(project, link);
                    scope
                        .link_targets
                        .insert(link.to_owned(), target.to_owned());
                }) {
                    scope.track_path(project, &target);
                }
                match validate(project, magento, &protected, &path, cache) {
                    Ok((canonical, exists)) => scope.entries.push(Entry {
                        path,
                        canonical,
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
        scope.protected = protected;
        scope
    }
}

#[derive(Default)]
pub(crate) struct Scope {
    active: bool,
    protected: Vec<(&'static str, PathBuf)>,
    watch_paths: BTreeSet<PathBuf>,
    link_targets: BTreeMap<PathBuf, PathBuf>,
    pub(super) entries: Vec<Entry>,
    pub(super) skipped: Vec<Skipped>,
}

pub(super) struct Entry {
    pub(super) path: PathBuf,
    canonical: PathBuf,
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
            && ([path, canonical].into_iter().any(|candidate| {
                self.entries.iter().any(|entry| {
                    candidate.starts_with(&entry.path) || candidate.starts_with(&entry.canonical)
                }) || self.under_local_cache(magento, candidate)
            }))
    }

    pub(crate) fn fingerprint(&self, policy: &Policy) -> Result<String> {
        let mut hash = Sha256::new();
        hash.update(b"magento-index-exclusion-scope-v1\0");
        hash.update(serde_json::to_vec(policy)?);
        hash.update((self.entries.len() as u64).to_le_bytes());
        for entry in &self.entries {
            hash_path(&mut hash, &entry.path);
            hash_path(&mut hash, &entry.canonical);
        }
        hash.update((self.protected.len() as u64).to_le_bytes());
        for (_, path) in &self.protected {
            hash_path(&mut hash, path);
        }
        Ok(format!("{:x}", hash.finalize()))
    }

    fn track_path(&mut self, project: &Path, path: &Path) {
        self.watch_paths.extend(
            path.ancestors()
                .take_while(|ancestor| ancestor.starts_with(project))
                .map(Path::to_owned),
        );
    }

    pub(crate) fn exclusion_links_changed(&self) -> bool {
        self.link_targets
            .iter()
            .any(|(link, target)| !link.read_link().is_ok_and(|current| current == *target))
    }

    /// Keep events on the rule itself visible so creating or replacing a
    /// directory or a symlink can change the next scope.
    pub(crate) fn ignores_event(&self, magento: &Path, path: &Path) -> bool {
        self.active
            && !self.watch_paths.contains(path)
            && (self.entries.iter().any(|entry| {
                (path != entry.path && path.starts_with(&entry.path))
                    || (path != entry.canonical && path.starts_with(&entry.canonical))
            }) || path
                .parent()
                .is_some_and(|parent| self.under_local_cache(magento, parent)))
    }
    fn under_local_cache(&self, magento: &Path, path: &Path) -> bool {
        path.ancestors()
            .take_while(|ancestor| *ancestor != magento && ancestor.starts_with(magento))
            .any(|ancestor| {
                ancestor.file_name().is_some_and(|name| name == ".cache")
                    && !self
                        .protected
                        .iter()
                        .any(|(_, protected)| protected.starts_with(ancestor))
                    && ancestor
                        .symlink_metadata()
                        .is_ok_and(|metadata| metadata.is_dir())
            })
    }
}

fn hash_path(hash: &mut Sha256, path: &Path) {
    let bytes = path.as_os_str().as_encoded_bytes();
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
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

fn protected_paths(project: &Path, magento: &Path) -> Vec<(&'static str, PathBuf)> {
    let mut paths = Vec::new();
    for &directory in PROTECTED {
        let logical = magento.join(directory);
        if let Some(canonical) = prospective_target(project, &logical, |_, _| {})
            && canonical != logical
        {
            paths.push((directory, canonical));
        }
        paths.push((directory, logical));
    }
    paths
}

fn validate(
    project: &Path,
    magento: &Path,
    protected: &[(&str, PathBuf)],
    path: &Path,
    cache: bool,
) -> Result<(PathBuf, bool), String> {
    validate_scope(project, magento, protected, path, cache, false)?;
    let (canonical, exists) = canonical_candidate(project, path)?;
    if canonical != path {
        // A real .cache directory reached through a symlinked parent is still
        // a cache. A .cache symlink to a protected source directory is not.
        let cache = cache
            && path
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir());
        validate_scope(project, magento, protected, &canonical, cache, true)?;
    }
    Ok((canonical, exists))
}

fn validate_scope(
    project: &Path,
    magento: &Path,
    protected_paths: &[(&str, PathBuf)],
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
    for (directory, protected) in protected_paths {
        if path.starts_with(protected) && (!cache || path == protected) {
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

pub(super) fn cache_directories(project: &Path, magento: &Path) -> (Vec<String>, Vec<Skipped>) {
    let mut pending = BTreeSet::from([(magento.to_owned(), magento.to_owned())]);
    let mut directories = BTreeSet::new();
    let mut caches = BTreeSet::new();
    let mut skipped = Vec::new();
    let mut visited = 0;
    'scan: while let Some((directory, target)) = pending.pop_first() {
        if !directories.insert(target.clone()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&target) else {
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
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_dir() && !kind.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let path = directory.join(&name);
            let relative = path.strip_prefix(magento).ok().and_then(Path::to_str);
            if relative.is_some_and(|relative| DEFAULTS.iter().any(|(rule, _)| *rule == relative))
                || name == ".git"
                || name == ".idea"
            {
                continue;
            }
            if name == ".cache" {
                if kind.is_dir()
                    && let Some(relative) = relative
                {
                    caches.insert(relative.into());
                }
            } else if kind.is_dir() {
                pending.insert((path, entry.path()));
            } else if kind.is_symlink()
                && let Ok(target) = entry.path().canonicalize()
                && target.starts_with(project)
                && target.is_dir()
            {
                pending.insert((path, target));
            }
        }
    }
    (caches.into_iter().collect(), skipped)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn changes_to_intermediate_exclusion_links_remain_visible_inside_output() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let output = root.join("var/cache");
        let target = root.join("components/acme/one");
        fs::create_dir_all(&output).unwrap();
        fs::create_dir_all(&target).unwrap();
        let selected = output.join("selected");
        let route = output.join("route");
        symlink("route", &selected).unwrap();
        symlink(&target, &route).unwrap();
        let policy = Policy {
            active: true,
            additional: vec!["var/cache/selected".into()],
        };
        let scope = policy.scope(&root, &root, &[]);
        assert!(scope.ignores_event(&root, &output.join("unrelated")));
        assert!(!scope.ignores_event(&root, &selected));
        assert!(!scope.ignores_event(&root, &route));
    }
}
