use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read},
    ops::Range,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use roxmltree::{Document, ParsingOptions};
use serde_json::Value;

use crate::exclusions::Scope;

pub(crate) const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Source {
    pub file: PathBuf,
    pub root: String,
    pub etc: String,
    pub view: Option<String>,
    pub editable: bool,
}

pub(crate) fn read_limited(file: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(file)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    Ok(bytes)
}

pub(crate) fn relative(project: &Path, path: &Path) -> Result<String> {
    let path = path.strip_prefix(project)?;
    if path.as_os_str().is_empty() {
        return Ok(".".into());
    }
    Ok(path.to_str().context("Source path is not UTF-8")?.into())
}

pub(crate) fn resolve_root(project: &Path, path: &Path) -> Result<PathBuf> {
    let absolute = project.join(path);
    let canonical = absolute
        .canonicalize()
        .context("Magento root must be an existing directory inside this project.")?;
    ensure!(
        canonical.is_dir() && canonical.starts_with(project),
        "Magento root must be an existing directory inside this project."
    );
    Ok(canonical)
}

fn source_target(
    project: &Path,
    magento: &Path,
    path: &Path,
    scope: &Scope,
) -> io::Result<Option<PathBuf>> {
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if !target.starts_with(project)
        || !path.starts_with(project)
        || scope.excludes(magento, path, &target)
    {
        return Ok(None);
    }
    let excluded = [
        "generated",
        "pub/static",
        "var",
        ".git",
        "app/design",
        "app/etc",
    ];
    Ok((!excluded.iter().any(|entry| {
        target.starts_with(magento.join(entry)) || target.starts_with(project.join(entry))
    }))
    .then_some(target))
}

fn packages(project: &Path, magento: &Path, root: &Path, scope: &Scope) -> Result<Vec<PathBuf>> {
    fn directories(
        project: &Path,
        magento: &Path,
        path: &Path,
        scope: &Scope,
    ) -> io::Result<Vec<PathBuf>> {
        let Some(target) = source_target(project, magento, path, scope)? else {
            return Ok(Vec::new());
        };
        if !target.is_dir() {
            return Ok(Vec::new());
        }
        let mut paths = Vec::new();
        for entry in fs::read_dir(target)? {
            let child = path.join(entry?.file_name());
            if source_target(project, magento, &child, scope)?.is_some_and(|target| target.is_dir())
            {
                paths.push(child);
            }
        }
        Ok(paths)
    }

    let mut modules = Vec::new();
    for vendor in directories(project, magento, root, scope)? {
        modules.extend(directories(project, magento, &vendor, scope)?);
    }
    Ok(modules)
}

pub(crate) fn modules(
    project: &Path,
    magento: &Path,
    scope: &Scope,
) -> Result<BTreeMap<String, Source>> {
    let manifest = magento.join("composer.json");
    let composer = match source_target(project, magento, &manifest, scope)? {
        Some(target) if target.is_file() => {
            let bytes = read_limited(&target, MAX_SOURCE_BYTES)?;
            serde_json::from_slice::<Value>(&bytes).ok()
        }
        _ => None,
    };
    let vendor = composer
        .as_ref()
        .and_then(|value| value.pointer("/config/vendor-dir"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("vendor");
    let vendor = Path::new(vendor);
    ensure!(
        vendor
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
            && vendor
                .components()
                .any(|part| matches!(part, Component::Normal(_))),
        "Composer vendor-dir must point to a source directory inside the Magento root."
    );

    let mut roots = BTreeMap::from([(magento.to_owned(), magento == project)]);
    for root in packages(project, magento, &magento.join(vendor), scope)? {
        roots.insert(root, false);
    }
    for root in packages(project, magento, &magento.join("app/code"), scope)? {
        roots.insert(root, true);
    }
    let mut files = BTreeMap::new();
    for (root, editable) in roots {
        let etc = root.join("etc");
        let file = etc.join("module.xml");
        let Some(target) = source_target(project, magento, &file, scope)? else {
            continue;
        };
        if !target.is_file() {
            continue;
        }
        let view = root.join("view");
        let view = source_target(project, magento, &view, scope)?
            .filter(|path| path.is_dir())
            .map(|_| relative(project, &view))
            .transpose()?;
        files.insert(
            relative(project, &file)?,
            Source {
                file: target,
                root: relative(project, &root)?,
                etc: relative(project, &etc)?,
                view,
                editable,
            },
        );
    }
    Ok(files)
}

pub(crate) fn declarations(bytes: &[u8]) -> Result<Vec<(String, Range<usize>)>> {
    let xml = std::str::from_utf8(bytes)?;
    let document = Document::parse_with_options(
        xml,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: 50_000,
            ..ParsingOptions::default()
        },
    )?;
    let root = document.root_element();
    let mut declarations = Vec::new();
    let mut seen = BTreeSet::new();
    if root.tag_name().name() == "config" && root.tag_name().namespace().is_none() {
        for node in root
            .children()
            .filter(|child| child.has_tag_name("module") && child.tag_name().namespace().is_none())
        {
            if let Some(name) = node
                .attribute("name")
                .filter(|name| !name.trim().is_empty() && seen.insert(*name))
            {
                declarations.push((name.to_owned(), node.range()));
            }
        }
    }
    // Entity-expanded attributes are owned by the parsed document.
    Ok(declarations)
}
