use std::{
    collections::{BTreeMap, HashMap},
    env, fs, io,
    path::{Component, Path, PathBuf},
};

use serde_json::{Value, json};

use crate::{
    discovery,
    project::{Project, failure},
};

pub(crate) mod ddev;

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
    let environment = discover(&project.path, &magento, &settings.cli_tool_candidates);
    json!({
        "status":"ok","successful":true,"projectPath":project.path,"magentoPath":magento,
        "configurationRevision":settings.revision,"configurationWritten":false,"runtimeProbed":false,
        "description":describe_files(&project.path, &magento, &settings.cli_tool_candidates, &environment),
    })
}

pub(crate) struct CliEnvironment {
    pub(crate) search_roots: Vec<PathBuf>,
    /// Ordered by wrapper kind and runtime preference.
    pub(crate) wrappers: Vec<Wrapper>,
    pub(crate) ddev: Option<ddev::Environment>,
}

/// Read a runtime snapshot for the canonical checkout and its configured Magento root.
pub(crate) fn discover(project: &Path, magento: &Path, candidates: &[String]) -> CliEnvironment {
    let roots = search_roots(project, magento);
    CliEnvironment {
        search_roots: roots.iter().map(|root| root.to_path_buf()).collect(),
        wrappers: discover_wrappers(project, &roots, candidates),
        ddev: ddev::discover(project, magento),
    }
}

fn describe_files(
    project: &Path,
    magento: &Path,
    candidates: &[String],
    environment: &CliEnvironment,
) -> String {
    let roots = &environment.search_roots;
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
    if let Some(ddev) = &environment.ddev {
        let report = ddev.report();
        lines.extend([
            String::new(),
            format!("DDEV configuration: {}", ddev.config_file.display()),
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
    if environment.wrappers.is_empty() {
        lines.push("No project-local CLI wrappers were detected.".to_owned());
        lines.push(
            "Set cliToolCandidates with configure_magento_project to include custom wrappers."
                .to_owned(),
        );
    } else {
        lines.push("Detected wrappers:".to_owned());
        report_wrappers(&mut lines, project, magento, &environment.wrappers);
    }
    lines.join("\n")
}

fn search_roots<'a>(project: &Path, magento: &'a Path) -> Vec<&'a Path> {
    let compose = magento
        .ancestors()
        .take_while(|path| path.starts_with(project))
        .find(|path| has_compose(project, path));
    let mut roots = Vec::new();
    if let Some(directory) = compose.filter(|path| *path != magento) {
        roots.push(directory);
    }
    roots.push(magento);
    roots
}

pub(crate) fn has_compose(project: &Path, root: &Path) -> bool {
    COMPOSE_FILES
        .iter()
        .any(|name| confined(project, &root.join(name)).is_some_and(|path| path.is_file()))
}

pub(crate) struct Wrapper {
    pub(crate) path: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) name: String,
    root: usize,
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
                        cwd: root.to_path_buf(),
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

fn report_wrappers(lines: &mut Vec<String>, project: &Path, magento: &Path, wrappers: &[Wrapper]) {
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
        let cwd = &wrapper.cwd;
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

pub(crate) fn is_magerun(name: &str) -> bool {
    MAGERUN_NAMES
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
}

pub(crate) fn confined(project: &Path, path: &Path) -> Option<PathBuf> {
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

pub(crate) fn relative(project: &Path, path: &Path) -> String {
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

pub(crate) fn readable(path: &Path) -> bool {
    #[cfg(unix)]
    return can_access(path, libc::R_OK);
    #[cfg(not(unix))]
    fs::File::open(path).is_ok()
}

pub(crate) fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    return can_access(path, libc::X_OK);
    #[cfg(not(unix))]
    path.extension().is_some_and(|ext| {
        ["exe", "bat", "cmd"]
            .iter()
            .any(|suffix| ext.eq_ignore_ascii_case(suffix))
    })
}

pub(crate) fn shell_quote(word: &str) -> String {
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

pub(crate) fn php_shebang(line: &str) -> Option<(&str, bool)> {
    let mut words = line.strip_prefix("#!")?.split_ascii_whitespace();
    let interpreter = words.next()?;
    let (binary, env_php) = if interpreter == "/usr/bin/env" {
        (words.next()?, true)
    } else {
        (Path::new(interpreter).file_name()?.to_str()?, false)
    };
    let suffix = binary.strip_prefix("php")?;
    (Path::new(interpreter).is_absolute()
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        && words.next().is_none())
    .then_some((if env_php { binary } else { interpreter }, env_php))
}

pub(crate) fn find_executable(name: &str) -> Option<PathBuf> {
    env::var_os("PATH").and_then(|path| {
        env::split_paths(&path)
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(name))
            .find(|launcher| launcher.is_file() && executable(launcher))
    })
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn discovery_exposes_runtime_candidates_and_ddev_evidence() {
        let project = TempDir::new().unwrap();
        let root = project.path().canonicalize().unwrap();
        let compose = root.join("shop");
        let magento = compose.join("src");
        let file = |path: &Path, text: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        file(&compose.join("compose.yaml"), "services: {}\n");
        for directory in [&compose, &magento] {
            let wrapper = directory.join("bin/magento");
            file(&wrapper, "#!/bin/sh\nexit 0\n");
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let base = root.join(".ddev/config.yaml");
        let local = root.join(".ddev/config.local.yaml");
        file(&base, "name: shop\nworking_dir: {web: /old}\n");
        file(&local, "working_dir: {web: '/var/www/html/with spaces'}\n");

        let candidates = ["bin/magento".to_owned()];
        let environment = discover(&root, &magento, &candidates);
        assert_eq!(environment.search_roots, [compose.clone(), magento.clone()]);
        let wrappers: Vec<_> = environment
            .wrappers
            .iter()
            .map(|wrapper| {
                (
                    wrapper.name.as_str(),
                    wrapper.path.clone(),
                    wrapper.cwd.clone(),
                )
            })
            .collect();
        assert_eq!(
            wrappers,
            [
                ("magento", compose.join("bin/magento"), compose),
                ("magento", magento.join("bin/magento"), magento.clone()),
            ]
        );
        let ddev = environment.ddev.unwrap();
        assert_eq!(ddev.config_file, base);
        assert_eq!(ddev.project_root, root);
        assert_eq!(ddev.cwd, magento);
        assert_eq!(ddev.configuration.files, [base.clone(), local.clone()]);
        assert_eq!(ddev.configuration.settings["name"], json!("shop"));
        assert_eq!(ddev.configuration.sources["name"], base);
        assert_eq!(ddev.configuration.sources["working_dir.web"], local);
        assert_eq!(
            ddev.status(),
            if ddev.executable.is_some() {
                ddev::Status::Configured
            } else {
                ddev::Status::MissingLauncher
            }
        );
        assert_eq!(
            &ddev.exec_prefix.unwrap()[1..],
            [
                "exec",
                "--raw",
                "--service=web",
                "--project=shop",
                "--dir=/var/www/html/with spaces",
                "--",
            ]
        );

        file(&local, "working_dir: false\n");
        let ddev = discover(&root, &magento, &candidates).ddev.unwrap();
        assert_eq!(ddev.status(), ddev::Status::InvalidConfiguration);
        assert!(ddev.configuration.error.is_some());
        assert!(ddev.exec_prefix.is_none());
    }
}
