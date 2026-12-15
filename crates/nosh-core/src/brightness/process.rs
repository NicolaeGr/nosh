//! Process helpers for the brightness backends.
//!
//! DDC/CI calls run on a blocking task, so this module provides a blocking
//! runner with a timeout and the async runner used by the internal fallbacks.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::error::BrightnessError;

/// Whether a binary can be found on `PATH`.
pub fn command_exists(binary: &str) -> bool {
    if binary.contains('/') {
        return std::path::Path::new(binary).is_file();
    }
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|directory| directory.join(binary).is_file())
}

/// Kills a whole process group when dropped, unless disarmed. Commands start
/// in their own group so helpers spawned by a shell die with it.
struct GroupKill {
    pgid: Option<libc::pid_t>,
}

impl GroupKill {
    fn new(pid: Option<u32>) -> Self {
        Self {
            pgid: pid.and_then(|pid| libc::pid_t::try_from(pid).ok()),
        }
    }

    fn kill(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            if pgid > 0 {
                // SAFETY: killpg only sends a signal; the group was created
                // for this command by process_group(0).
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
            }
        }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        self.kill();
    }
}

fn read_pipe<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

fn command_result(
    binary: &str,
    status: std::process::ExitStatus,
    stdout: String,
    stderr: &str,
) -> Result<String, BrightnessError> {
    if status.success() {
        return Ok(stdout);
    }
    let message = stderr.trim();
    Err(BrightnessError::Command(if message.is_empty() {
        format!("{binary} exited with {status}")
    } else {
        message.to_string()
    }))
}

/// Runs a command with a timeout. Returns stdout, or an error that includes
/// stderr when the process exits unsuccessfully.
///
/// The pipes are drained while the command runs, so a large output cannot
/// fill a pipe and stall it. On a timeout the whole process group is killed
/// and reaped.
pub fn run_blocking(
    binary: &str,
    arguments: &[&str],
    timeout: Duration,
) -> Result<String, BrightnessError> {
    let mut child = Command::new(binary)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|error| BrightnessError::Unavailable(format!("cannot run {binary}: {error}")))?;
    let mut group = GroupKill::new(Some(child.id()));
    let stdout = read_pipe(child.stdout.take());
    let stderr = read_pipe(child.stderr.take());

    let started = Instant::now();
    let outcome = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    break Err(BrightnessError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                break Err(BrightnessError::Unavailable(format!(
                    "cannot wait for {binary}: {error}"
                )));
            }
        }
    };

    match outcome {
        Ok(status) => {
            // Anything left in the group would hold the pipes open.
            group.kill();
            let stdout = stdout.join().unwrap_or_default();
            let stderr = stderr.join().unwrap_or_default();
            command_result(binary, status, stdout, &stderr)
        }
        Err(error) => {
            group.kill();
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout.join();
            let _ = stderr.join();
            Err(error)
        }
    }
}

/// Async variant used by the command and brightnessctl backends.
///
/// The command runs in its own process group, which is killed on a timeout
/// or when the future is dropped.
pub async fn run_async(
    binary: &str,
    arguments: &[&str],
    timeout: Duration,
) -> Result<String, BrightnessError> {
    let mut command = tokio::process::Command::new(binary);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);

    let child = command
        .spawn()
        .map_err(|error| BrightnessError::Unavailable(format!("cannot run {binary}: {error}")))?;
    let mut group = GroupKill::new(child.id());

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| BrightnessError::Timeout)?
        .map_err(|error| BrightnessError::Unavailable(format!("cannot run {binary}: {error}")))?;
    group.disarm();

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    command_result(binary, output.status, stdout, &stderr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_is_on_the_path() {
        assert!(command_exists("sh"));
    }

    #[test]
    fn a_missing_binary_is_not_on_the_path() {
        assert!(!command_exists("nosh-test-binary-that-does-not-exist"));
    }

    #[test]
    fn a_blocking_command_returns_stdout() {
        let output = run_blocking("sh", &["-c", "printf 42"], Duration::from_secs(2)).unwrap();
        assert_eq!(output, "42");
    }

    #[test]
    fn a_large_blocking_output_does_not_stall() {
        let output = run_blocking(
            "sh",
            &["-c", "head -c 200000 /dev/zero | tr '\\0' x"],
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(output.len(), 200_000);
    }

    #[test]
    fn a_blocking_failure_reports_stderr() {
        let error = run_blocking(
            "sh",
            &["-c", "echo broken >&2; exit 3"],
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert_eq!(error, BrightnessError::Command("broken".to_string()));
    }

    #[test]
    fn a_blocking_timeout_kills_the_children_holding_the_pipes() {
        let started = Instant::now();
        let error = run_blocking(
            "sh",
            &["-c", "sleep 5 & sleep 5"],
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert_eq!(error, BrightnessError::Timeout);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn an_async_timeout_kills_the_children_holding_the_pipes() {
        let started = Instant::now();
        let error = run_async(
            "sh",
            &["-c", "sleep 5 & sleep 5"],
            Duration::from_millis(100),
        )
        .await
        .unwrap_err();
        assert_eq!(error, BrightnessError::Timeout);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn an_async_command_returns_stdout() {
        let output = run_async("sh", &["-c", "printf 42"], Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(output, "42");
    }

    #[test]
    fn a_blocking_timeout_is_reported() {
        let error = run_blocking("sh", &["-c", "sleep 2"], Duration::from_millis(100)).unwrap_err();
        assert_eq!(error, BrightnessError::Timeout);
    }
}
