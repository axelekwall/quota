//! Runs the real program in a pseudo-terminal.

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(10);

/// The running program and its folder, both gone at the end of the test.
struct Running(Child, PathBuf);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn pseudo_terminal() -> (File, OwnedFd) {
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
    unsafe {
        let made = libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &raw mut size);
        assert_eq!(made, 0, "openpty failed");
        // The program must not keep its own terminal open
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
        (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    }
}

/// Starts the TUI in a terminal of its own, which sends a signal when it closes only if it is
/// the controlling one.
fn start(name: &str, controlling: bool) -> (Running, File) {
    let (master, slave) = pseudo_terminal();
    let folder = std::env::temp_dir().join(format!("quota-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_quota"));
    // An empty PATH, so that no provider is asked
    command.env("QUOTA_DB", folder.join("quota.db")).env("PATH", &folder).env("TERM", "xterm-256color");
    command.stdin(slave.try_clone().unwrap()).stdout(slave.try_clone().unwrap()).stderr(slave.try_clone().unwrap());
    let terminal = slave.as_raw_fd();
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 || (controlling && libc::ioctl(terminal, libc::TIOCSCTTY as _, 0) < 0) {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    (Running(command.spawn().unwrap(), folder), master)
}

fn wait_for(master: &mut File, text: &str) {
    let started = Instant::now();
    let mut shown = Vec::new();
    while !String::from_utf8_lossy(&shown).contains(text) {
        assert!(started.elapsed() < LIMIT, "{text} did not show: {}", String::from_utf8_lossy(&shown));
        let mut ready = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut ready, 1, 100) } > 0 {
            let mut buffer = [0; 4096];
            let count = master.read(&mut buffer).expect("the TUI ended before it showed anything");
            shown.extend_from_slice(&buffer[..count]);
        }
    }
}

fn exits_when_its_terminal_closes(name: &str, controlling: bool) {
    let (mut running, mut master) = start(name, controlling);
    wait_for(&mut master, "Antigravity");
    // Lets it get to waiting for a key
    std::thread::sleep(Duration::from_millis(500));
    assert!(running.0.try_wait().unwrap().is_none(), "ended by itself");
    drop(master);
    let closed = Instant::now();
    while running.0.try_wait().unwrap().is_none() {
        assert!(closed.elapsed() < LIMIT, "still running after its terminal closed");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_tui_exits_when_its_terminal_closes() {
    exits_when_its_terminal_closes("controlling", true);
}

#[test]
fn the_tui_exits_when_its_terminal_closes_without_a_signal() {
    exits_when_its_terminal_closes("plain", false);
}
