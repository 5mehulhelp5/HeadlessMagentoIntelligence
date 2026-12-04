use std::{
    collections::BTreeSet,
    env,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::cli_environment::{self, Wrapper, confined, ddev, executable, is_magerun, readable};

use crate::protocol::Cancellation;

use super::{Failure, process};

const HEADER_BYTES: u64 = 65_536;
const FINGERPRINT_NAMES: &[&str] = &[
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
    ".env",
    "composer.lock",
    "composer.json",
    ".n98-magerun2",
    ".n98-magerun2.yaml",
    "n98-magerun2.yaml",
    "app/etc/n98-magerun2.yaml",
    "app/etc/config.php",
];
// Normalized body of the supported Mark Shust forwarding wrapper. Only its
// final forwarding line is used. The bootstrap itself can install the PHAR.
const MARK_SHUST_BOOTSTRAP: &str =
    "56402bad2137a2f891efce92becf94d1af232066fe727d8f95b905e28c8c2368";

pub(super) enum Candidate<'a> {
    Local(&'a Wrapper),
    Ddev(&'a ddev::Environment),
}

impl Candidate<'_> {
    pub(super) fn report(&self) -> Value {
        match self {
            Self::Local(wrapper) => {
                let name = wrapper.name.to_ascii_lowercase();
                let modern = matches!(
                    name.as_str(),
                    "n98-magerun2" | "magerun2" | "n98-magerun2.phar" | "magerun2.phar"
                );
                json!({"path":wrapper.path,"cwd":wrapper.cwd,"identityVerified":false,
                    "family":if modern {"magerun2_candidate"} else {"unverified_alias"}})
            }
            Self::Ddev(ddev) => json!({
                "path":ddev.config_file,"cwd":ddev.cwd,"identityVerified":false,"family":"magerun2_candidate",
                "runtime":"ddev","executable":ddev.executable,"ddevProjectRoot":ddev.project_root,"service":"web",
                "configuration":ddev.configuration.report(),
            }),
        }
    }

    pub(super) fn plan<'a>(&'a self, project: &Path, magento: &Path) -> Result<Plan<'a>, Failure> {
        match self {
            Self::Local(wrapper) => plan_local(project, magento, wrapper),
            Self::Ddev(ddev) => {
                if let Some(message) = &ddev.configuration.error {
                    return Err(Failure::new("invalid_configuration", message.clone()));
                }
                let launcher = ddev.executable.as_ref().ok_or_else(|| {
                    Failure::new(
                        "missing_launcher",
                        "DDEV was configured, but its executable is unavailable on PATH.",
                    )
                })?;
                let mut argv = ddev
                    .exec_prefix
                    .clone()
                    .expect("valid DDEV configuration has a prefix");
                argv.push("magerun2".into());
                let mut files = ddev.configuration.files.clone();
                files.push(launcher.clone());
                Ok(Plan {
                    argv,
                    cwd: ddev.cwd.clone(),
                    source: ddev.config_file.clone(),
                    files,
                    runtime: Runtime::Ddev(ddev),
                    php: None,
                })
            }
        }
    }
}

enum Runtime<'a> {
    Local,
    Docker { launcher: PathBuf, target: String },
    Ddev(&'a ddev::Environment),
}

pub(super) struct Plan<'a> {
    pub(super) argv: Vec<String>,
    pub(super) cwd: PathBuf,
    source: PathBuf,
    files: Vec<PathBuf>,
    runtime: Runtime<'a>,
    // Resolve the PHP launcher once for raw PHP and Composer bin proxies.
    php: Option<PathBuf>,
}

impl Plan<'_> {
    pub(super) fn is_ddev(&self) -> bool {
        matches!(self.runtime, Runtime::Ddev(_))
    }

    pub(super) fn report(&self) -> Value {
        let runtime = match self.runtime {
            Runtime::Local => "local",
            Runtime::Docker { .. } => "docker_wrapper",
            Runtime::Ddev(_) => "ddev",
        };
        json!({"argv":self.argv,"cwd":self.cwd,"runtime":runtime,"sourceWrapper":self.source})
    }

    pub(super) fn terminal_guidance(&self) -> Value {
        let command = self
            .argv
            .iter()
            .map(String::as_str)
            .chain(["--version"])
            .map(cli_environment::shell_quote)
            .collect::<Vec<_>>()
            .join(" ");
        json!({"command":command,"cwd":self.cwd,
            "message":"Check that DDEV is running before invoking this command in your terminal."})
    }

    pub(super) fn fingerprint(&self, project: &Path, magento: &Path) -> Fingerprint {
        let mut files = self.files.iter().cloned().collect::<BTreeSet<_>>();
        for directory in [project, magento, &self.cwd] {
            files.extend(FINGERPRINT_NAMES.iter().map(|name| directory.join(name)));
        }
        let ddev_launcher = match self.runtime {
            Runtime::Ddev(ddev) => ddev.executable.as_ref(),
            _ => None,
        };
        let files = files
            .into_iter()
            .map(|file| {
                let metadata = if Some(&file) == ddev_launcher || Some(&file) == self.php.as_ref() {
                    fs::metadata(&file).ok()
                } else {
                    confined(project, &file).and_then(|path| fs::metadata(path).ok())
                };
                (
                    file,
                    metadata.filter(fs::Metadata::is_file).map(FileStamp::from),
                )
            })
            .collect();
        Fingerprint {
            cwd: self.cwd.clone(),
            argv: self.argv.clone(),
            magento: magento.to_owned(),
            files,
        }
    }

    pub(super) fn check_installation(&self, cancelled: &Cancellation) -> Result<(), Failure> {
        if let Runtime::Docker { launcher, target } = &self.runtime {
            let argv = [
                path_string(launcher)?,
                "test".into(),
                "-f".into(),
                target.clone(),
            ];
            let result = process::run(&argv, &self.cwd, cancelled)?;
            if !result.status.success() {
                return Err(if result.stderr.iter().all(u8::is_ascii_whitespace) {
                    Failure::new(
                        "missing_installation",
                        "The Magerun file is missing in the selected container.",
                    )
                } else {
                    Failure::unavailable()
                });
            }
        }
        Ok(())
    }

    pub(super) fn probe(
        &self,
        arguments: &[&str],
        ddev_checked: &mut bool,
        cancelled: &Cancellation,
    ) -> Result<Vec<u8>, Failure> {
        if let Runtime::Ddev(ddev) = self.runtime
            && !*ddev_checked
        {
            let mut argv = vec![
                self.argv[0].clone(),
                "describe".into(),
                "--skip-hooks".into(),
                "--json-output".into(),
            ];
            if let Some(name) = ddev.configuration.string("name") {
                // Use the positional name expected by DDEV, treating it as data.
                if name.starts_with('-') {
                    return Err(Failure::new(
                        "invalid_configuration",
                        "The DDEV project name cannot start with a hyphen.",
                    ));
                }
                argv.push(name.to_owned());
            }
            let result = process::run(&argv, &ddev.project_root, cancelled)?;
            let status = [&result.stdout, &result.stderr]
                .into_iter()
                .flat_map(|stream| stream.split(|byte| *byte == b'\n'))
                .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
                .find_map(|line| {
                    line.pointer("/raw/status")
                        .and_then(Value::as_str)
                        .filter(|status| !status.is_empty())
                        .map(str::to_owned)
                });
            match status.as_deref() {
                Some("running") if result.status.success() => *ddev_checked = true,
                Some(status) if status != "running" => {
                    return Err(Failure::new(
                        "environment_not_running",
                        "DDEV did not report a running project. Check its status before retrying.",
                    ));
                }
                _ => {
                    return Err(Failure::new(
                        "runtime_unavailable",
                        "DDEV could not report project status with hooks disabled.",
                    ));
                }
            }
        }
        let mut argv = self.argv.clone();
        if self.argv[0] == "php" {
            argv[0] = path_string(self.php.as_deref().ok_or_else(|| {
                Failure::new(
                    "missing_launcher",
                    "The PHP executable is unavailable on PATH.",
                )
            })?)?;
        }
        argv.extend(arguments.iter().map(|value| (*value).to_owned()));
        let result = process::run(&argv, &self.cwd, cancelled)?;
        if result.status.success() {
            Ok(result.stdout)
        } else if self.is_ddev() {
            Err(if result.status.code() == Some(127) {
                Failure::new(
                    "missing_installation",
                    "Magerun is unavailable in the selected DDEV container.",
                )
            } else {
                Failure::unavailable()
            })
        } else {
            Err(Failure::new(
                "probe_failed",
                format!("Metadata probe failed ({}).", result.status),
            ))
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Fingerprint {
    cwd: PathBuf,
    argv: Vec<String>,
    magento: PathBuf,
    files: Vec<(PathBuf, Option<FileStamp>)>,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, u32),
}

impl From<fs::Metadata> for FileStamp {
    fn from(file: fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            size: file.len(),
            modified: file.modified().ok(),
            #[cfg(unix)]
            identity: (file.dev(), file.ino(), file.mode()),
        }
    }
}

fn plan_local<'a>(project: &Path, magento: &Path, wrapper: &Wrapper) -> Result<Plan<'a>, Failure> {
    let cwd = &wrapper.cwd;
    let mut path = wrapper.path.clone();
    let mut visited = BTreeSet::new();
    let mut files = Vec::new();
    for _ in 0..8 {
        let checked = confined(project, &path)
            .filter(|target| target.is_file() && readable(target))
            .ok_or_else(|| {
                Failure::new(
                    "missing_installation",
                    "The Magerun file is missing, unreadable, or outside the project.",
                )
            })?;
        if !visited.insert(checked.clone()) {
            break;
        }
        files.push(path.clone());
        let mut header = Vec::new();
        File::open(&checked)
            .and_then(|file| file.take(HEADER_BYTES + 1).read_to_end(&mut header))
            .map_err(|_| Failure::unavailable())?;
        let raw_php = header.starts_with(b"<?php");
        let shebang = header
            .split(|byte| *byte == b'\n')
            .next()
            .and_then(|line| std::str::from_utf8(line).ok())
            .and_then(php_shebang);
        if raw_php || shebang.is_some() {
            let mut argv = Vec::new();
            if raw_php || !cfg!(unix) || !executable(&checked) {
                argv.push("php".into());
            }
            argv.extend([
                path_string(&path)?,
                format!("--root-dir={}", path_string(magento)?),
            ]);
            let php = match shebang {
                Some((interpreter, false)) if argv[0] != "php" => Some(PathBuf::from(interpreter)),
                _ => find_php(
                    shebang
                        .filter(|_| argv[0] != "php")
                        .map_or("php", |(name, _)| name),
                ),
            };
            if let Some(php) = &php {
                files.push(php.clone());
            }
            return Ok(Plan {
                argv,
                cwd: cwd.clone(),
                source: wrapper.path.clone(),
                files,
                runtime: Runtime::Local,
                php,
            });
        }

        if header.len() as u64 > HEADER_BYTES {
            break;
        }
        let text = std::str::from_utf8(&header).map_err(|_| unsupported())?;
        let body = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect::<Vec<_>>();
        let Some(last) = body.last() else { break };
        let Some(forwarding) = last.strip_suffix(" \"$@\"") else {
            break;
        };
        let forwarding = forwarding.strip_prefix("exec ").unwrap_or(forwarding);
        let words = forwarding.split(' ').collect::<Vec<_>>();
        match words.as_slice() {
            [launcher, target] | [launcher, "php", target]
                if matches!(
                    launcher.strip_prefix("./").unwrap_or(launcher),
                    "bin/cli" | "bin/clinotty"
                ) && (body.len() == 1
                    || format!("{:x}", Sha256::digest(body.join("\n")))
                        == MARK_SHUST_BOOTSTRAP)
                    && forward_target(target).is_some_and(is_magerun)
                    && (target.starts_with("bin/") || target.starts_with("vendor/bin/")) =>
            {
                let launcher = confined(project, &cwd.join("bin/clinotty"))
                    .filter(|target| target.is_file() && executable(target))
                    .ok_or_else(|| Failure::new("missing_launcher", "The Docker wrapper requires executable bin/clinotty inside the project."))?;
                let target = (*target).to_owned();
                let argv = vec![path_string(&launcher)?, "php".into(), target.clone()];
                files.extend(
                    [
                        "bin/clinotty",
                        "bin/cli",
                        "bin/docker-compose",
                        "bin/application-compose",
                        "bin/common",
                    ]
                    .into_iter()
                    .map(|name| cwd.join(name)),
                );
                return Ok(Plan {
                    argv,
                    cwd: cwd.clone(),
                    source: wrapper.path.clone(),
                    files,
                    runtime: Runtime::Docker { launcher, target },
                    php: None,
                });
            }
            [target] | ["php", target] if body.len() == 1 && forward_target(target).is_some() => {
                path = cwd.join(target);
            }
            _ => break,
        }
    }
    Err(unsupported())
}

fn unsupported() -> Failure {
    Failure::new(
        "unsupported_wrapper",
        "The selected file is neither a PHP entrypoint nor a supported forwarding wrapper.",
    )
}

fn path_string(path: &Path) -> Result<String, Failure> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Failure::new("invalid_configuration", "Runtime paths must be UTF-8."))
}

fn forward_target(target: &str) -> Option<&str> {
    let target = target.strip_prefix("./").unwrap_or(target);
    let name = target
        .strip_prefix("bin/")
        .or_else(|| target.strip_prefix("vendor/bin/"))
        .or_else(|| target.ends_with(".phar").then_some(target))?;
    (!matches!(name, "" | "." | "..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)))
    .then_some(name)
}

fn php_shebang(line: &str) -> Option<(&str, bool)> {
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

fn find_php(name: &str) -> Option<PathBuf> {
    env::var_os("PATH").and_then(|path| {
        env::split_paths(&path)
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(name))
            .find(|launcher| launcher.is_file() && executable(launcher))
    })
}
