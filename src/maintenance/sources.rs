use std::{
    collections::{BTreeSet, VecDeque},
    io,
    path::{Path, PathBuf},
};

use crate::{cli_environment::confined, discovery::read_limited};

use super::{Check, Finding, runtime::Runtime};

const MODULE_CONFIG: &str = "app/etc/config.php";
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_MODULE_XML: u64 = 128 * 1024;

pub(super) fn valid_path(path: &str) -> bool {
    !path.trim().is_empty()
        && path.len() <= 4096
        && !path
            .chars()
            .any(|character| character.is_control() || character == '\\')
        && !path
            .as_bytes()
            .get(..2)
            .is_some_and(|head| head[0].is_ascii_alphabetic() && head[1] == b':')
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

pub(super) fn valid_module(name: &str) -> bool {
    let Some((vendor, module)) = name.split_once('_') else {
        return false;
    };
    let starts_with_letter = |value: &str| {
        value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
    };
    starts_with_letter(vendor)
        && starts_with_letter(module)
        && vendor.bytes().all(|byte| byte.is_ascii_alphanumeric())
        && module
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

struct Observed {
    root: PathBuf,
    enabled: BTreeSet<String>,
    additions: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct ModuleLists(VecDeque<Observed>);

impl ModuleLists {
    fn observe(&mut self, root: &Path, config_changed: bool) -> io::Result<BTreeSet<String>> {
        let previous = self
            .0
            .iter()
            .position(|row| row.root == root)
            .and_then(|index| self.0.remove(index));
        let Some(file) = confined(root, &root.join(MODULE_CONFIG)).filter(|file| file.is_file())
        else {
            return Ok(BTreeSet::new());
        };
        if file.metadata()?.len() > MAX_CONFIG_BYTES {
            return Ok(BTreeSet::new());
        }
        let bytes = read_limited(&file, MAX_CONFIG_BYTES)?;
        let config = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
        let Some(enabled) = enabled_modules(config) else {
            return Ok(BTreeSet::new());
        };
        let (additions, report) = match previous {
            Some(previous) if previous.enabled == enabled => {
                let report = if config_changed {
                    previous.additions.clone()
                } else {
                    BTreeSet::new()
                };
                (previous.additions, report)
            }
            Some(previous) => {
                let added = enabled
                    .difference(&previous.enabled)
                    .cloned()
                    .collect::<BTreeSet<_>>();
                (added.clone(), added)
            }
            None => (BTreeSet::new(), BTreeSet::new()),
        };
        if self.0.len() == 32 {
            self.0.pop_front();
        }
        self.0.push_back(Observed {
            root: root.to_owned(),
            enabled,
            additions,
        });
        Ok(report)
    }

    pub(super) fn find(
        &mut self,
        check: Check,
        runtime: &Runtime<'_>,
        paths: &[&str],
        modules: &[&str],
    ) -> io::Result<Vec<Finding>> {
        let mut findings = Vec::new();
        let mut enabled = BTreeSet::new();
        if check == Check::Setup {
            enabled = self.observe(runtime.root, paths.contains(&MODULE_CONFIG))?;
            enabled.extend(modules.iter().map(|name| (*name).to_owned()));
        }
        if check == Check::Composer
            && paths
                .iter()
                .any(|path| matches!(*path, "composer.json" | "composer.lock"))
            && !runtime.root.join("composer.lock").try_exists()?
        {
            return Ok(vec![super::verify::missing_lock()]);
        }
        for path in paths {
            let evidence = format!("Changed file: {path}");
            match check {
                Check::Setup if setup_path(path) => {
                    let is_module_list = *path == MODULE_CONFIG;
                    if is_module_list && !enabled.is_empty()
                        || path.ends_with("/etc/module.xml")
                            && module_without_setup(runtime.root, path)?
                    {
                        continue;
                    }
                    let module = source_module(path);
                    let item = module
                        .clone()
                        .or_else(|| vendor_package(path))
                        .unwrap_or_else(|| (*path).to_owned());
                    findings.push(
                        Finding::new(
                            if is_module_list {
                                "module_list_changed"
                            } else {
                                "setup_source_changed"
                            },
                            "advisory",
                            item,
                            evidence,
                            if is_module_list {
                                "Compare the enabled modules with the previous deployment."
                            } else {
                                "Verify setup:db:status in the selected runtime."
                            },
                        )
                        .with_module(module),
                    );
                }
                Check::Cache => {
                    for &cache in cache_types(path) {
                        findings.push(Finding::new("source_cache_type", "advisory", cache, evidence.clone(),
                            if cache == "full_page" {"If the affected storefront response is cached, clean the full-page cache."}
                            else {"If the edited content is stale, clean the reported cache type."},
                        ).with_command(runtime.suggest(&["bin/magento","cache:clean",cache])));
                    }
                }
                Check::Composer if matches!(*path, "composer.json" | "composer.lock") => {
                    findings.push(changed(check, path, evidence))
                }
                Check::Patches
                    if *path == ".magento.env.yaml"
                        || path.strip_prefix("m2-hotfixes/").is_some_and(|name| {
                            name.ends_with(".patch") && !name.contains('/')
                        }) =>
                {
                    findings.push(changed(check, path, evidence))
                }
                _ => {}
            }
        }
        findings.extend(enabled.into_iter().map(|name| Finding::new("module_enabled", "advisory", name.clone(),
            format!("The module-list change enables {name}. DB validators only cover inspected modules."),
            "Confirm the module enablement deployment and run its setup workflow if still pending.",
        ).with_module(Some(name))));
        Ok(findings)
    }
}

fn changed(check: Check, path: &str, evidence: String) -> Finding {
    Finding::new(
        "maintenance_source_changed",
        "advisory",
        path,
        evidence,
        match check {
            Check::Composer => "Verify composer_install in the selected environment.",
            _ => "Verify ece_patches in the selected environment.",
        },
    )
}

fn enabled_modules(config: &str) -> Option<BTreeSet<String>> {
    let (_, values) = config
        .split_once("'modules'")
        .or_else(|| config.split_once("\"modules\""))?;
    let values = values
        .trim_start()
        .strip_prefix("=>")?
        .trim_start()
        .strip_prefix('[')?;
    let (values, _) = values.split_once(']')?;
    let mut enabled = BTreeSet::new();
    for field in values
        .split(',')
        .map(str::trim)
        .filter(|field| !field.is_empty())
    {
        let (name, value) = field.split_once("=>")?;
        let name = name.trim();
        let name = name
            .strip_prefix('\'')
            .and_then(|name| name.strip_suffix('\''))
            .or_else(|| {
                name.strip_prefix('"')
                    .and_then(|name| name.strip_suffix('"'))
            })?;
        if !valid_module(name) {
            return None;
        }
        match value.trim() {
            "0" => {}
            "1" => {
                enabled.insert(name.to_owned());
            }
            _ => return None,
        }
    }
    Some(enabled)
}

fn source_module(path: &str) -> Option<String> {
    let mut parts = path.strip_prefix("app/code/")?.split('/');
    Some(format!("{}_{}", parts.next()?, parts.next()?))
}

fn vendor_package(path: &str) -> Option<String> {
    let mut parts = path.strip_prefix("vendor/")?.split('/');
    Some(format!("{}/{}", parts.next()?, parts.next()?))
}

fn setup_path(path: &str) -> bool {
    path.ends_with("/etc/db_schema.xml")
        || path.ends_with("/etc/module.xml")
        || path == MODULE_CONFIG
        || path.ends_with(".php")
            && path.split('/').collect::<Vec<_>>().windows(4).any(|parts| {
                parts[0] == "Setup" && parts[1] == "Patch" && matches!(parts[2], "Data" | "Schema")
            })
}

fn module_without_setup(root: &Path, path: &str) -> io::Result<bool> {
    let Some(file) = confined(root, &root.join(path)).filter(|path| path.is_file()) else {
        return Ok(false);
    };
    if file.metadata()?.len() > MAX_MODULE_XML {
        return Ok(false);
    }
    let bytes = read_limited(&file, MAX_MODULE_XML)?;
    let text = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
    // Preserve advice for malformed or unrecognized declarations.
    Ok(roxmltree::Document::parse(text)
        .ok()
        .is_some_and(|document| {
            document.root_element().children().any(|node| {
                node.has_tag_name("module") && node.attribute("setup_version").is_none()
            }) && !document.root_element().children().any(|node| {
                node.has_tag_name("module") && node.attribute("setup_version").is_some()
            })
        }))
}

fn cache_types(path: &str) -> &'static [&'static str] {
    let (directory, file) = path.rsplit_once('/').unwrap_or(("", path));
    let parent = directory.rsplit('/').next().unwrap_or_default();
    if matches!(parent, "layout" | "page_layout") && file.ends_with(".xml") {
        if directory.starts_with("app/design/frontend/")
            || directory
                .split('/')
                .collect::<Vec<_>>()
                .windows(2)
                .any(|parts| parts[0] == "view" && matches!(parts[1], "frontend" | "base"))
        {
            &["layout", "full_page"]
        } else {
            &["layout"]
        }
    } else if path.ends_with("/etc/config.xml") {
        &["config"]
    } else if file.ends_with(".csv")
        && (parent == "i18n"
            || directory
                .strip_prefix("app/i18n/")
                .is_some_and(|relative| relative.split('/').count() == 2))
    {
        &["translate"]
    } else {
        &[]
    }
}
