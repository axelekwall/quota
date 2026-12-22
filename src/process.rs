//! Runs a provider's CLI with a hard timeout, and leaves no process behind.

use anyhow::{Context, Result, bail};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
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
    RUNNING.lock().unwrap().cancelled || signalled()
}

/// How long the program may take to end by itself after a signal.
const END_TIME: Duration = Duration::from_secs(2);

/// Set by the signal handler.
static STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();

fn signalled() -> bool {
    STOP.get().is_some_and(|stop| stop.load(Ordering::Relaxed))
}

/// Ends the running commands when quota itself is told to stop: they lead their own process
/// groups, so a Ctrl-C in the terminal does not reach them. The caller then checks `cancelled`.
pub fn cancel_on_signals() -> Result<()> {
    let stop = STOP.get_or_init(Default::default);
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register(signal, stop.clone())?;
    }
    // A flag to poll, as the handler may do little more, and waking a thread through a socket
    // fails in some sandboxes
    std::thread::spawn(move || {
        while !signalled() {
            std::thread::sleep(Duration::from_millis(100));
        }
        cancel_all();
        // The TUI may never get to check: crossterm reads forever from a terminal that is gone
        std::thread::sleep(END_TIME);
        std::process::exit(130);
    });
    Ok(())
}

/// A child that leads its own process group (process_group(0)), so helpers it starts can be
/// ended with it.
struct Group {
    child: Child,
    reaped: bool,
}

impl Group {
    fn id(&self) -> i32 {
        self.child.id() as i32
    }

    /// Whether the child has exited. Leaves it unreaped, so its id stays its own.
    fn has_exited(&self) -> bool {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let options = libc::WEXITED | libc::WNOWAIT | libc::WNOHANG;
        let ok = unsafe { libc::waitid(libc::P_PID, self.child.id() as libc::id_t, &mut info, options) } == 0;
        ok && unsafe { info.si_pid() } != 0
    }

    /// Kills what is left of the group and reaps the child, under the lock so that its id
    /// cannot be reused while it is still listed.
    fn end(&mut self) -> std::io::Result<ExitStatus> {
        let mut running = RUNNING.lock().unwrap();
        if !self.reaped {
            unsafe { libc::kill(-self.id(), libc::SIGKILL) };
        }
        self.reaped = true;
        let status = self.child.wait();
        let id = self.id();
        running.groups.retain(|group| *group != id);
        status
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

pub struct Output {
    pub stdout: String,
    /// Why the command failed although it printed something.
    pub failure: Option<String>,
}

/// Feeds `input` to the command and returns its stdout up to and including the first line
/// `done` accepts, or all of it when the command ends by itself.
pub fn run(cmd: &mut Command, input: &str, timeout: Duration, done: impl Fn(&str) -> bool) -> Result<Output> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let deadline = Instant::now() + timeout;
    let too_late = || anyhow::anyhow!("{program} did not answer within {}s", timeout.as_secs());

    let mut running = RUNNING.lock().unwrap();
    if running.cancelled || signalled() {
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
    let mut group = Group { child, reaped: false };

    // Held open while `input` is not empty: codex app-server stops at end of input
    let mut stdin = group.child.stdin.take();
    if input.is_empty() {
        stdin = None;
    } else if let Some(pipe) = &mut stdin {
        pipe.write_all(input.as_bytes()).with_context(|| format!("cannot write to {program}"))?;
    }

    let stdout = group.child.stdout.take().expect("stdout is piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let stderr = group.child.stderr.take().expect("stderr is piped");
    let (err_tx, err_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = err_tx.send(tail(stderr));
    });

    let mut out = String::new();
    loop {
        // Checked here too: output that keeps coming would never reach the receive timeout
        if Instant::now() >= deadline {
            return Err(too_late());
        }
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) => {
                let line = line.with_context(|| format!("cannot read from {program}"))?;
                out.push_str(&line);
                out.push('\n');
                if done(&line) {
                    return Ok(Output { stdout: out, failure: None });
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(stdin);
    while !group.has_exited() {
        if Instant::now() >= deadline {
            return Err(too_late());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = group.end()?;

    let failure = (!status.success() || out.trim().is_empty()).then(|| {
        let err = err_rx.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
        match err.lines().rfind(|l| !l.trim().is_empty()) {
            Some(line) => format!("{program}: {}", line.trim()),
            None if status.success() => format!("{program}: no output"),
            None => format!("{program} failed ({status})"),
        }
    });
    match failure {
        Some(failure) if out.trim().is_empty() => bail!(failure),
        failure => Ok(Output { stdout: out, failure }),
    }
}

/// Reads to the end, since a closed pipe can break the writer, but keeps only the last part.
fn tail(mut from: impl Read) -> String {
    const KEEP: usize = 16 * 1024;
    let (mut text, mut chunk) = (Vec::new(), [0; 8192]);
    while let Ok(n @ 1..) = from.read(&mut chunk) {
        text.extend_from_slice(&chunk[..n]);
        text.drain(..text.len().saturating_sub(KEEP));
    }
    String::from_utf8_lossy(&text).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, timeout_ms: u64, done: impl Fn(&str) -> bool) -> Result<Output> {
        run(Command::new("sh").args(["-c", script]), "", Duration::from_millis(timeout_ms), done)
    }

    fn error(result: Result<Output>) -> String {
        result.err().expect("an error").to_string()
    }

    #[test]
    fn stops_at_the_wanted_line_without_waiting_for_exit() {
        let start = Instant::now();
        assert_eq!(sh("echo a; echo b; sleep 30", 5000, |l| l == "b").unwrap().stdout, "a\nb\n");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn reports_timeout_stderr_and_missing_programs() {
        assert!(error(sh("sleep 30", 200, |_| false)).contains("did not answer"));
        assert!(error(sh("yes", 200, |_| false)).contains("did not answer"), "busy output");
        assert_eq!(error(sh("echo not signed in >&2; exit 1", 5000, |_| false)), "sh: not signed in");
        let missing = run(&mut Command::new("no-such-cli"), "", Duration::from_secs(1), |_| false);
        assert!(error(missing).contains("not installed"));
    }

    #[test]
    fn output_with_a_failed_exit_is_marked() {
        let out = sh("echo data; exit 3", 5000, |_| false).unwrap();
        assert_eq!(out.stdout, "data\n");
        assert!(out.failure.unwrap().contains("exit status: 3"));
    }

    #[test]
    fn a_flood_of_stderr_does_not_break_the_command() {
        let out = sh("head -c 300000 /dev/zero >&2 && echo data", 5000, |_| false).unwrap();
        assert_eq!((out.stdout.as_str(), out.failure), ("data\n", None));
    }
}
