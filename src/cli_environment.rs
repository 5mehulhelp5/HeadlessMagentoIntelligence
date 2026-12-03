use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    path::{Component, Path, PathBuf},
};

use serde_json::{Value, json};

use crate::{
    discovery,
    project::{Project, failure},
};

mod ddev;

const COMPOSE_FILES: &[&str] = &[
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];
const MAX_REPORTED_WRAPPERS: usize = 100;
const MAGERUN_NAMES: &[&str] = &[
    "n98-magerun2",
    "magerun2",
    "n98-magerun2.phar",
    "magerun2.phar",
    "n98-magerun",
    "n98-magerun.phar",
    "magerun",
];
const KNOWN_WRAPPERS: &[&str] = &[
    "magento",
    "n98-magerun2",
    "n98-magerun2.phar",
    "magerun2",
    "magerun2.phar",
    "n98-magerun",
    "n98-magerun.phar",
    "magerun",
    "composer",
    "grunt",
    "php",
    "cli",
    "console",
    "restart",
    "start",
    "stop",
    "up",
    "down",
    "status",
];

pub(crate) fn describe(project: &Project) -> Value {
    let settings = match project.load() {
        Ok(settings) => settings,
        Err(error) => return failure("invalid_configuration", &error.to_string()),
    };
    if !settings.enabled {
        return failure(
            "disabled",
            "Magento integration is disabled. Use configure_magento_project.",
        );
    }
    let Some(path) = settings.magento_path else {
        return failure("unconfigured", "Configure the Magento root first.");
    };
    let magento = match discovery::resolve_root(&project.path, &path) {
        Ok(root) => root,
        Err(error) => return failure("invalid_configuration", &error.to_string()),
    };
    json!({
        "status":"ok","successful":true,"projectPath":project.path,"magentoPath":magento,
        "configurationRevision":settings.revision,"configurationWritten":false,"runtimeProbed":false,
        "description":describe_files(&project.path, &magento, &settings.cli_tool_candidates),
    })
}

fn describe_files(project: &Path, magento: &Path, candidates: &[String]) -> String {
    let roots = search_roots(project, magento);
    let wrappers = discover_wrappers(project, &roots, candidates);
    let mut lines = vec![
        "Magento CLI environment".to_owned(),
        "Prefer project-local wrappers for Magento, PHP, Composer, Magerun, and environment commands.".to_owned(),
        format!("Configured wrapper candidates: {}", candidates.join(", ")),
        format!("Search roots: {}", roots.iter().map(|root| relative(project, root)).collect::<Vec<_>>().join(", ")),
        format!("Preferred CLI directory: {}", roots[0].display()),
        "Selection: prefer scripts beside the nearest Docker Compose configuration inside the project, with Magento-root scripts as fallbacks.".to_owned(),
    ];
    if magento != project {
        lines.push(format!(
            "Configured Magento root: ./{}",
            relative(project, magento)
        ));
    }
    if let Some((config, report)) = ddev::discover(project, magento) {
        lines.extend([
            String::new(),
            format!("DDEV configuration: {}", config.display()),
            serde_json::to_string_pretty(&report).expect("DDEV report is serializable"),
        ]);
        if let Some(example) = report
            .pointer("/terminalGuidance/command")
            .and_then(Value::as_str)
        {
            lines.push(format!("  example: {example}"));
        }
    }
    lines.push(String::new());
    if wrappers.is_empty() {
        lines.push("No project-local CLI wrappers were detected.".to_owned());
        lines.push(
            "Set cliToolCandidates with configure_magento_project to include custom wrappers."
                .to_owned(),
        );
    } else {
        lines.push("Detected wrappers:".to_owned());
        report_wrappers(&mut lines, project, magento, &roots, &wrappers);
    }
    lines.join("\n")
}

fn search_roots<'a>(project: &Path, magento: &'a Path) -> Vec<&'a Path> {
    let compose = magento
        .ancestors()
        .take_while(|path| path.starts_with(project))
        .find(|path| {
            COMPOSE_FILES
                .iter()
                .any(|name| confined(project, &path.join(name)).is_some_and(|path| path.is_file()))
        });
    let mut roots = Vec::new();
    if let Some(directory) = compose.filter(|path| *path != magento) {
        roots.push(directory);
    }
    roots.push(magento);
    roots
}

struct Wrapper {
    path: PathBuf,
    root: usize,
    name: String,
}

fn discover_wrappers(project: &Path, roots: &[&Path], candidates: &[String]) -> Vec<Wrapper> {
    let magerun_paths = MAGERUN_NAMES
        .iter()
        .flat_map(|name| {
            [
                format!("bin/{name}"),
                format!("vendor/bin/{name}"),
                (*name).to_owned(),
            ]
        })
        .collect::<Vec<_>>();
    let mut detected = BTreeMap::new();
    for (index, root) in roots.iter().enumerate() {
        let relative_root = root
            .strip_prefix(project)
            .expect("search roots are inside the project");
        let configured = candidates
            .iter()
            .chain(&magerun_paths)
            .map(Path::new)
            .filter(|path| {
                path.components()
                    .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
            })
            .map(|path| {
                if path.starts_with(relative_root) {
                    project.join(path)
                } else {
                    root.join(path)
                }
            });
        let bin = root.join("bin");
        let scripts = directory_entries(project, &bin)
            .ok()
            .into_iter()
            .flatten()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| !name.starts_with('.'))
            });
        for path in configured.chain(scripts) {
            if roots.iter().rposition(|root| path.starts_with(root)) != Some(index)
                || detected.contains_key(&path)
            {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if let Some(target) = confined(project, &path)
                && target.is_file()
                && readable(&target)
                && (executable(&target) || is_magerun(name))
            {
                let name = name.to_owned();
                detected.insert(
                    path.clone(),
                    Wrapper {
                        path,
                        root: index,
                        name,
                    },
                );
            }
        }
    }
    let mut wrappers = detected.into_values().collect::<Vec<_>>();
    wrappers.sort_by_cached_key(|wrapper| {
        let name = wrapper.name.to_ascii_lowercase();
        let candidate_rank = candidates
            .iter()
            .position(|candidate| {
                let base = candidate.rsplit('/').next().unwrap_or(candidate);
                if is_magerun(&name) {
                    is_magerun(base)
                } else {
                    base.eq_ignore_ascii_case(&name)
                }
            })
            .unwrap_or_else(|| {
                candidates.len()
                    + if is_magerun(&name) {
                        1
                    } else {
                        KNOWN_WRAPPERS
                            .iter()
                            .position(|known| *known == name)
                            .unwrap_or(KNOWN_WRAPPERS.len() + 1)
                    }
            });
        (
            candidate_rank,
            wrapper.root,
            magerun_priority(wrapper, candidates, project),
            name,
            wrapper.path.clone(),
        )
    });
    wrappers
}

fn magerun_priority(wrapper: &Wrapper, candidates: &[String], project: &Path) -> usize {
    let name = wrapper.name.to_ascii_lowercase();
    let Some(name_rank) = MAGERUN_NAMES
        .iter()
        .position(|candidate| *candidate == name)
    else {
        return 0;
    };
    let vendor_bin = relative(project, &wrapper.path)
        .split('/')
        .collect::<Vec<_>>()
        .windows(2)
        .any(|segments| segments == ["vendor", "bin"]);
    let path_rank = if vendor_bin {
        200
    } else if name.ends_with(".phar") {
        100
    } else {
        0
    };
    let name_rank = candidates
        .iter()
        .position(|path| path.rsplit('/').next() == Some(wrapper.name.as_str()))
        .map_or(50 + name_rank, |index| index.min(50));
    path_rank + name_rank
}

fn report_wrappers(
    lines: &mut Vec<String>,
    project: &Path,
    magento: &Path,
    roots: &[&Path],
    wrappers: &[Wrapper],
) {
    let mut preferred = HashMap::new();
    for wrapper in wrappers.iter().take(MAX_REPORTED_WRAPPERS) {
        let command = format!("./{}", relative(project, &wrapper.path));
        let name = wrapper.name.to_ascii_lowercase();
        let group = if is_magerun(&name) {
            "magerun_candidate"
        } else {
            &wrapper.name
        };
        let first = preferred.entry(group).or_insert_with(|| command.clone());
        let cwd = roots[wrapper.root];
        let (kind, usage, example) = wrapper_help(&name);
        lines.extend([
            command.clone(),
            format!("  type: {kind}"),
            if command == *first { "  selection: preferred".to_owned() } else {
                format!("  selection: fallback for {first}; use only when the preferred script is unavailable")
            },
            format!("  working directory: {}", cwd.display()),
            format!("  use: {usage}"),
        ]);
        if magento != project && !wrapper.path.starts_with(magento) {
            lines.push(format!(
                "  location: outside configured Magento root `./{}`",
                relative(project, magento)
            ));
        }
        if let Some(arguments) = example {
            let invocation = shell_quote(&format!("./{}", relative(cwd, &wrapper.path)));
            let example = if arguments.is_empty() {
                invocation
            } else {
                format!("{invocation} {arguments}")
            };
            lines.push(format!("  example: {example}"));
        }
    }
    if wrappers.len() > MAX_REPORTED_WRAPPERS {
        lines.push(format!(
            "{} additional scripts omitted.",
            wrappers.len() - MAX_REPORTED_WRAPPERS
        ));
    }
    if wrappers.iter().any(|tool| is_magerun(&tool.name)) {
        lines.extend([
            String::new(),
            "Magerun versions are unverified. Use magento_intelligence to discover the available runtime tools.".to_owned(),
        ]);
    }
    lines.extend([
        String::new(),
        "Run each preferred wrapper from its reported working directory. Fallback scripts may use a different runtime.".to_owned(),
    ]);
}

fn wrapper_help(name: &str) -> (&'static str, &'static str, Option<&'static str>) {
    match name {
        "magento" => (
            "Magento CLI wrapper",
            "Use for Magento CLI commands in this runtime.",
            Some("cache:flush"),
        ),
        "composer" => (
            "Composer wrapper",
            "Use for Composer commands in this runtime.",
            Some("install"),
        ),
        "php" => (
            "PHP wrapper",
            "Use for PHP commands in this runtime.",
            Some("-v"),
        ),
        "grunt" => (
            "frontend build wrapper",
            "Use to compile project frontend assets.",
            Some("less:THEMENAME"),
        ),
        "cli" | "console" => (
            "project CLI wrapper",
            "Use for the project's documented CLI commands.",
            Some("list"),
        ),
        "start" | "stop" | "restart" | "up" | "down" | "status" => (
            "environment wrapper",
            "Use for the local project environment.",
            Some(""),
        ),
        name if is_magerun(name) => {
            let kind = if MAGERUN_NAMES[..4].contains(&name) {
                "n98-magerun2 candidate (version unverified)"
            } else {
                "magerun candidate (may be Magento 1; version unverified)"
            };
            (
                kind,
                "Verify the installed version and commands before use.",
                None,
            )
        }
        _ => (
            "project wrapper",
            "Use for the project's documented commands.",
            None,
        ),
    }
}

fn is_magerun(name: &str) -> bool {
    MAGERUN_NAMES
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
}

fn confined(project: &Path, path: &Path) -> Option<PathBuf> {
    let target = path.canonicalize().ok()?;
    (path.starts_with(project) && target.starts_with(project)).then_some(target)
}

fn directory_entries(project: &Path, directory: &Path) -> io::Result<Vec<PathBuf>> {
    let target = confined(project, directory).ok_or(io::ErrorKind::NotFound)?;
    let mut files = fs::read_dir(target)?
        .map(|entry| entry.map(|entry| directory.join(entry.file_name())))
        .collect::<io::Result<Vec<_>>>()?;
    files.sort_unstable_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(files)
}

fn relative(project: &Path, path: &Path) -> String {
    discovery::relative(project, path).unwrap_or_else(|_| path.display().to_string())
}

#[cfg(unix)]
fn can_access(path: &Path, mode: libc::c_int) -> bool {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    CString::new(path.as_os_str().as_bytes()).is_ok_and(|path| {
        // The C string stays alive for the call, which only checks file permissions.
        unsafe { libc::access(path.as_ptr(), mode) == 0 }
    })
}

fn readable(path: &Path) -> bool {
    #[cfg(unix)]
    return can_access(path, libc::R_OK);
    #[cfg(not(unix))]
    fs::File::open(path).is_ok()
}

fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    return can_access(path, libc::X_OK);
    #[cfg(not(unix))]
    path.extension().is_some_and(|ext| {
        ["exe", "bat", "cmd"]
            .iter()
            .any(|suffix| ext.eq_ignore_ascii_case(suffix))
    })
}

fn shell_quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./=:-".contains(&byte))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}
