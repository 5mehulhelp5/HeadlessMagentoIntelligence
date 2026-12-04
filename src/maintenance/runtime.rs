use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use crate::{
    cli_environment::{self, confined, ddev, executable, find_executable, php_shebang},
    probe::{self, Failure, Output, check_cancelled},
    protocol::Cancellation,
};

use super::Suggestion;

const COMPOSER_FLAGS: [&str; 4] = [
    "--no-plugins",
    "--no-scripts",
    "--no-interaction",
    "--no-ansi",
];

enum Kind {
    Local {
        magento: PathBuf,
        php: Option<PathBuf>,
        composer: Option<PathBuf>,
    },
    ProjectWrapper(Vec<String>),
    Ddev(Box<ddev::Environment>),
    Compose,
}

pub(super) struct Runtime<'a> {
    pub(super) root: &'a Path,
    cwd: PathBuf,
    kind: Kind,
    problem: Option<String>,
    checked: bool,
    cancelled: &'a Cancellation,
}

impl<'a> Runtime<'a> {
    pub(super) fn discover(
        project: &Path,
        root: &'a Path,
        candidates: &[String],
        cancelled: &'a Cancellation,
    ) -> Self {
        let environment = cli_environment::discover(project, root, candidates);
        let wrapper = environment
            .wrappers
            .iter()
            .find(|wrapper| wrapper.name == "magento");
        let cwd = wrapper.map_or(root, |wrapper| wrapper.cwd.as_path());
        let magento =
            wrapper.map_or_else(|| root.join("bin/magento"), |wrapper| wrapper.path.clone());
        let header = confined(project, &magento).and_then(|path| read_header(&path).ok());
        let forwarding = header.as_deref().is_some_and(forwards_to_container);
        let (kind, cwd, problem) = if forwarding || cwd != root {
            let launcher = confined(project, &cwd.join("bin/clinotty"))
                .filter(|path| path.is_file() && executable(path))
                .and_then(|path| path.to_str().map(str::to_owned));
            let problem = (!forwarding || launcher.is_none()).then(|| {
                "The selected project wrapper has no supported noninteractive launcher.".to_owned()
            });
            (
                Kind::ProjectWrapper(launcher.into_iter().collect()),
                cwd.to_owned(),
                problem,
            )
        } else if let Some(ddev) = environment.ddev {
            let problem = ddev.configuration.error.clone().or_else(|| {
                ddev.executable.is_none().then(|| {
                    "DDEV was configured, but the executable is unavailable on PATH.".to_owned()
                })
            });
            let cwd = ddev.cwd.clone();
            (Kind::Ddev(Box::new(ddev)), cwd, problem)
        } else if cli_environment::has_compose(project, &environment.search_roots[0]) {
            (
                Kind::Compose,
                cwd.to_owned(),
                Some("No supported CLI launcher was found beside Compose.".into()),
            )
        } else {
            let local = |name| {
                environment
                    .wrappers
                    .iter()
                    .find(|wrapper| wrapper.name == name && wrapper.cwd == cwd)
                    .map(|wrapper| wrapper.path.clone())
            };
            let problem = (magento.symlink_metadata().is_ok()
                && !header.as_deref().is_some_and(php_header))
            .then(|| {
                "The selected Magento wrapper does not identify a supported runtime.".to_owned()
            });
            (
                Kind::Local {
                    magento,
                    php: local("php"),
                    composer: local("composer"),
                },
                cwd.to_owned(),
                problem,
            )
        };
        Self {
            root,
            cwd,
            kind,
            problem,
            checked: false,
            cancelled,
        }
    }

    pub(super) fn label(&self) -> String {
        let kind = match self.kind {
            Kind::Local { .. } => "local",
            Kind::ProjectWrapper(_) => "project_wrapper",
            Kind::Ddev(_) => "ddev",
            Kind::Compose => "compose",
        };
        format!(
            "{kind} @ {} (Magento: {})",
            self.cwd.display(),
            self.root.display()
        )
    }

    fn argv(&self, command: &[&str]) -> Result<Vec<String>, Failure> {
        if let Some(problem) = &self.problem {
            return Err(Failure::new("runtime_unavailable", problem.clone()));
        }
        let mut argv = match &self.kind {
            Kind::ProjectWrapper(prefix) => prefix.clone(),
            Kind::Ddev(ddev) => ddev
                .exec_prefix
                .clone()
                .expect("valid DDEV configuration has a prefix"),
            Kind::Compose => unreachable!("unsupported Compose runtime has a problem"),
            Kind::Local {
                magento,
                php,
                composer,
            } => {
                let tool = command[0];
                let php = php.as_deref().unwrap_or_else(|| Path::new("php"));
                let launcher = match tool {
                    "bin/magento" => magento,
                    "php" => php,
                    "composer" => composer.as_deref().unwrap_or_else(|| Path::new("composer")),
                    _ => Path::new(tool),
                };
                let launcher_text = launcher.to_str().ok_or_else(Failure::unavailable)?;
                let entrypoint = tool == "bin/magento"
                    || launcher
                        .file_name()
                        .is_some_and(|name| name == "ece-patches");
                let raw_php = entrypoint
                    && (tool != "bin/magento" || confined(self.root, launcher).is_some())
                    && read_header(launcher).is_ok_and(|header| header.starts_with("<?php"));
                let needs_php = entrypoint && (raw_php || !cfg!(unix) || !executable(launcher));
                let mut argv = Vec::new();
                if needs_php {
                    argv.push(php.to_str().ok_or_else(Failure::unavailable)?.to_owned());
                }
                argv.push(launcher_text.to_owned());
                argv.extend(command[1..].iter().map(|arg| (*arg).to_owned()));
                return Ok(argv);
            }
        };
        argv.extend(command.iter().map(|arg| (*arg).to_owned()));
        Ok(argv)
    }

    pub(super) fn suggest(&self, command: &[&str]) -> Option<Suggestion> {
        self.argv(command).ok().map(|argv| Suggestion {
            argv,
            cwd: self.cwd.clone(),
        })
    }

    pub(super) fn probe(&mut self, command: &[&str]) -> Result<Output, Failure> {
        check_cancelled(self.cancelled)?;
        // Validate the default local Magento entrypoint even when discovery
        // omitted a nonexecutable, missing, or out-of-project file.
        if command[0] == "bin/magento"
            && let Kind::Local { magento, .. } = &self.kind
        {
            confined(self.root, magento)
                .filter(|path| {
                    path.is_file() && read_header(path).is_ok_and(|header| php_header(&header))
                })
                .ok_or_else(|| {
                    Failure::new(
                        "runtime_unavailable",
                        "The local Magento PHP entrypoint is unavailable.",
                    )
                })?;
        }
        let mut argv = self.argv(command)?;
        if let Kind::Ddev(ddev) = &self.kind
            && !self.checked
        {
            probe::require_ddev_running(ddev, self.cancelled).map_err(maintenance_failure)?;
            self.checked = true;
        }
        if matches!(argv[0].as_str(), "php" | "composer") {
            argv[0] = find_executable(&argv[0])
                .and_then(|launcher| launcher.to_str().map(str::to_owned))
                .ok_or_else(|| {
                    Failure::new(
                        "runtime_unavailable",
                        "The selected launcher is unavailable on PATH.",
                    )
                })?;
        }
        probe::run(&argv, &self.cwd, self.cancelled).map_err(maintenance_failure)
    }

    pub(super) fn output(&mut self, command: &[&str]) -> Result<Vec<u8>, Failure> {
        let output = self.probe(command)?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(Failure::new(
                "probe_failed",
                format!(
                    "{} exited {}. Check the selected environment.",
                    command[0],
                    exit_code(&output)
                ),
            ))
        }
    }

    pub(super) fn validate_lock(&mut self) -> Result<Output, Failure> {
        let mut command = vec!["composer"];
        command.extend(COMPOSER_FLAGS);
        command.extend(["validate", "--check-lock", "--no-check-publish"]);
        self.probe(&command)
    }

    pub(super) fn composer_path(&mut self, key: &str) -> Result<String, Failure> {
        let mut command = vec!["composer"];
        command.extend(COMPOSER_FLAGS);
        command.extend(["config", key, "--absolute"]);
        let stdout = self.output(&command)?;
        let path = std::str::from_utf8(&stdout)
            .ok()
            .map(str::trim)
            .filter(|path| {
                (path.starts_with('/')
                    || path.as_bytes().get(..3).is_some_and(|prefix| {
                        prefix[0].is_ascii_alphabetic()
                            && prefix[1] == b':'
                            && b"/\\".contains(&prefix[2])
                    }))
                    && !path.chars().any(char::is_control)
                    && path.len() <= 4096
            });
        path.map(str::to_owned).ok_or_else(|| {
            Failure::new(
                "composer_path_unknown",
                format!("Invalid Composer {key} response."),
            )
        })
    }

    pub(super) fn php(&mut self, source: &str, args: &[&str]) -> Result<Vec<u8>, Failure> {
        let snippet = source
            .strip_prefix("<?php")
            .expect("bundled PHP probe")
            .trim();
        let mut command = vec!["php", "-r", snippet, "--"];
        command.extend(args);
        self.output(&command)
    }
}

fn read_header(path: &Path) -> std::io::Result<String> {
    if !path.is_file() {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(8193).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn forwards_to_container(header: &str) -> bool {
    if header.len() > 8192 {
        return false;
    }
    let mut lines = header
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let line = lines.next().unwrap_or_default();
    let line = line.strip_prefix("exec ").unwrap_or(line);
    matches!(
        line.strip_prefix("./").unwrap_or(line),
        "bin/cli bin/magento \"$@\"" | "bin/clinotty bin/magento \"$@\""
    ) && lines.next().is_none()
}

fn php_header(header: &str) -> bool {
    header.starts_with("<?php") || header.lines().next().and_then(php_shebang).is_some()
}

pub(super) fn exit_code(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

fn maintenance_failure(mut failure: Failure) -> Failure {
    failure.status = match failure.status {
        "timeout" | "output_limit" => "probe_incomplete",
        "missing_launcher" | "invalid_configuration" => "runtime_unavailable",
        status => status,
    };
    failure
}
