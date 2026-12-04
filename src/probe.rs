use std::{
    path::Path,
    process::{Command, ExitStatus, Stdio},
    time::Duration,
};

#[cfg(unix)]
use std::io::{self, Read};

use serde_json::{Value, json};

use crate::{cli_environment::ddev, protocol::Cancellation};

#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) status: &'static str,
    pub(crate) message: String,
}

impl Failure {
    pub(crate) fn new(status: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub(crate) fn unavailable() -> Self {
        Self::new(
            "runtime_unavailable",
            "The selected runtime could not complete its diagnostic probe.",
        )
    }

    pub(crate) fn apply(self, reply: &mut Value) {
        reply["status"] = json!(self.status);
        reply["message"] = json!(self.message);
    }
}

pub(crate) fn check_cancelled(cancelled: &Cancellation) -> Result<(), Failure> {
    if cancelled.is_cancelled() {
        Err(Failure::new(
            "cancelled",
            "The diagnostic request was cancelled.",
        ))
    } else {
        Ok(())
    }
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_STDOUT: usize = 4 * 1024 * 1024;
const MAX_STDERR: usize = 64 * 1024;

#[derive(Debug)]
pub(crate) struct Output {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

pub(crate) fn run(
    argv: &[String],
    cwd: &Path,
    cancelled: &Cancellation,
) -> Result<Output, Failure> {
    check_cancelled(cancelled)?;
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    capture(command, cancelled, PROBE_TIMEOUT, MAX_STDOUT, MAX_STDERR)
}

pub(crate) fn require_ddev_running(
    ddev: &ddev::Environment,
    cancelled: &Cancellation,
) -> Result<(), Failure> {
    let executable = ddev
        .executable
        .as_deref()
        .and_then(Path::to_str)
        .ok_or_else(|| {
            Failure::new(
                "missing_launcher",
                "DDEV was configured, but its executable is unavailable on PATH.",
            )
        })?;
    let mut argv = vec![
        executable.to_owned(),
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
    let result = run(&argv, &ddev.project_root, cancelled)?;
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
        Some("running") if result.status.success() => (),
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
    Ok(())
}

#[cfg(unix)]
fn capture(
    mut command: Command,
    cancelled: &Cancellation,
    timeout: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<Output, Failure> {
    use std::{os::unix::process::CommandExt, thread, time::Instant};

    let mut child = command.process_group(0).spawn().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Failure::new("missing_launcher", "The probe launcher was not found.")
        } else {
            Failure::unavailable()
        }
    })?;
    let result = (|| {
        let mut stdout = Pipe::new(child.stdout.take().expect("stdout is piped"), stdout_limit)?;
        let mut stderr = Pipe::new(child.stderr.take().expect("stderr is piped"), stderr_limit)?;
        let started = Instant::now();
        loop {
            check_cancelled(cancelled)?;
            if started.elapsed() >= timeout {
                return Err(Failure::new("timeout", "The diagnostic probe timed out."));
            }
            stdout.drain()?;
            stderr.drain()?;
            let status = child.try_wait().map_err(|_| Failure::unavailable())?;
            if let Some(status) = status.filter(|_| stdout.eof && stderr.eof) {
                return Ok(Output {
                    status,
                    stdout: stdout.bytes,
                    stderr: stderr.bytes,
                });
            }
            thread::sleep(Duration::from_millis(10));
        }
    })();
    if result.is_err() {
        // The child is the leader of a new process group. Terminate descendants
        // too, including a launcher that left a descendant holding a pipe.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = child.wait();
    }
    result
}

#[cfg(not(unix))]
fn capture(
    _command: Command,
    _cancelled: &Cancellation,
    _timeout: Duration,
    _stdout_limit: usize,
    _stderr_limit: usize,
) -> Result<Output, Failure> {
    Err(Failure::new(
        "runtime_unavailable",
        "Diagnostic probes require a Unix host.",
    ))
}

#[cfg(unix)]
struct Pipe<R> {
    reader: R,
    bytes: Vec<u8>,
    limit: usize,
    eof: bool,
}

#[cfg(unix)]
impl<R: Read + std::os::fd::AsRawFd> Pipe<R> {
    fn new(reader: R, limit: usize) -> Result<Self, Failure> {
        let fd = reader.as_raw_fd();
        // Both calls operate on the owned read end of the pipe.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(Failure::unavailable());
        }
        Ok(Self {
            reader,
            bytes: Vec::new(),
            limit,
            eof: false,
        })
    }

    fn drain(&mut self) -> Result<(), Failure> {
        let mut buffer = [0; 8192];
        while !self.eof {
            match self.reader.read(&mut buffer) {
                Ok(0) => self.eof = true,
                Ok(count) if self.bytes.len() + count <= self.limit => {
                    self.bytes.extend_from_slice(&buffer[..count]);
                }
                Ok(_) => {
                    return Err(Failure::new(
                        "output_limit",
                        "The diagnostic probe exceeded its output limit.",
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(Failure::unavailable()),
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    #[test]
    fn bounds_both_streams_even_if_the_child_exits() {
        for script in ["printf 0123456789", "printf 0123456789 >&2"] {
            let result = capture(
                shell(script),
                &Cancellation::default(),
                Duration::from_secs(1),
                8,
                8,
            );
            assert_eq!(result.unwrap_err().status, "output_limit");
        }
    }

    #[test]
    fn timeout_also_applies_to_descendants_holding_pipes() {
        let start = Instant::now();
        let result = capture(
            shell("/bin/sleep 15 & exit 0"),
            &Cancellation::default(),
            Duration::from_millis(100),
            8,
            8,
        );
        assert_eq!(result.unwrap_err().status, "timeout");
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
