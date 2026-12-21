//! Runs a provider's CLI with a hard timeout, and leaves no process behind.

use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

/// The running children, so that quitting can end them.
struct Running {
    groups: Vec<i32>,
    cancelled: bool,
}

static RUNNING: Mutex<Running> = Mutex::new(Running { groups: Vec::new(), cancelled: false });

/// Ends every running command, and lets no new one start.
pub fn cancel_all() {
    let mut running = RUNNING.lock().unwrap();
    running.cancelled = true;
    for group in &running.groups {
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
}

pub fn cancelled() -> bool {
    RUNNING.lock().unwrap().cancelled
}

/// Kills the child's whole process group when dropped, so helpers it started go too.
struct Group(Child);

impl Drop for Group {
    fn drop(&mut self) {
        // The child leads its own group (process_group(0)). It is reaped under the lock, so
        // its id cannot be reused while it is still listed.
        let id = self.0.id() as i32;
        let mut running = RUNNING.lock().unwrap();
        unsafe { libc::kill(-id, libc::SIGKILL) };
        let _ = self.0.wait();
        running.groups.retain(|group| *group != id);
    }
}

/// Feeds `input` to the command and returns its stdout up to and including the first line
/// `done` accepts, or all of it when the command ends by itself.
pub fn run(cmd: &mut Command, input: &str, timeout: Duration, done: impl Fn(&str) -> bool) -> Result<String> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let mut running = RUNNING.lock().unwrap();
    if running.cancelled {
        bail!("cancelled");
    }
    let child = cmd
        // A neutral directory: the CLIs pick up project settings from the current one
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => anyhow::anyhow!("{program} is not installed or not on PATH"),
            _ => anyhow::Error::new(e).context(format!("cannot start {program}")),
        })?;
    running.groups.push(child.id() as i32);
    drop(running);
    let mut group = Group(child);
    let deadline = Instant::now() + timeout;

    // Held open while `input` is not empty: codex app-server stops at end of input
    let mut stdin = group.0.stdin.take();
    if input.is_empty() {
        stdin = None;
    } else if let Some(pipe) = &mut stdin {
        pipe.write_all(input.as_bytes()).with_context(|| format!("cannot write to {program}"))?;
    }

    let stdout = group.0.stdout.take().expect("stdout is piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let stderr = group.0.stderr.take().expect("stderr is piped");
    let (err_tx, err_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stderr.take(64 * 1024).read_to_end(&mut text);
        let _ = err_tx.send(String::from_utf8_lossy(&text).into_owned());
    });

    let mut out = String::new();
    loop {
        // Checked here too: output that keeps coming would never reach the receive timeout
        if Instant::now() >= deadline {
            bail!("{program} did not answer within {}s", timeout.as_secs());
        }
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) => {
                let line = line.with_context(|| format!("cannot read from {program}"))?;
                out.push_str(&line);
                out.push('\n');
                if done(&line) {
                    return Ok(out);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(stdin);
    if out.trim().is_empty() {
        let err = err_rx.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
        let reason = err.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("no output").trim().to_owned();
        bail!("{program}: {reason}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, timeout_ms: u64, done: impl Fn(&str) -> bool) -> Result<String> {
        run(Command::new("sh").args(["-c", script]), "", Duration::from_millis(timeout_ms), done)
    }

    #[test]
    fn stops_at_the_wanted_line_without_waiting_for_exit() {
        let start = Instant::now();
        assert_eq!(sh("echo a; echo b; sleep 30", 5000, |l| l == "b").unwrap(), "a\nb\n");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn reports_timeout_stderr_and_missing_programs() {
        assert!(sh("sleep 30", 200, |_| false).unwrap_err().to_string().contains("did not answer"));
        assert!(sh("yes", 200, |_| false).unwrap_err().to_string().contains("did not answer"), "busy output");
        assert_eq!(sh("echo not signed in >&2; exit 1", 5000, |_| false).unwrap_err().to_string(), "sh: not signed in");
        let missing = run(&mut Command::new("no-such-cli"), "", Duration::from_secs(1), |_| false);
        assert!(missing.unwrap_err().to_string().contains("not installed"));
    }
}
