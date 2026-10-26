//! Spawning a program on a fresh PTY as the leader of its own session.

use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use anyhow::{Context, Result};
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::pty::{Winsize, openpty};

/// Pixel size reported for one cell. Programs that ask for the window size in
/// pixels (CSI 14 t, TIOCGWINSZ) get cols and rows times this.
pub const CELL_WIDTH: u16 = 10;
pub const CELL_HEIGHT: u16 = 20;

pub struct Spawned {
    pub child: Child,
    pub master: OwnedFd,
}

pub fn winsize(cols: u16, rows: u16) -> Winsize {
    Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: cols.saturating_mul(CELL_WIDTH),
        ws_ypixel: rows.saturating_mul(CELL_HEIGHT),
    }
}

/// Run `command` under `bash -c` with the PTY slave as its controlling
/// terminal, so ^C, ^Z, job control and `/dev/tty` work as they do in a real
/// terminal.
pub fn spawn(
    command: &str,
    cwd: &Path,
    env: &[(String, String)],
    cols: u16,
    rows: u16,
) -> Result<Spawned> {
    let pty = openpty(Some(&winsize(cols, rows)), None).context("openpty")?;
    for fd in [&pty.master, &pty.slave] {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).context("set FD_CLOEXEC")?;
    }
    let flags = OFlag::from_bits_truncate(fcntl(&pty.master, FcntlArg::F_GETFL)?);
    fcntl(&pty.master, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).context("set O_NONBLOCK")?;

    let mut cmd = Command::new("/bin/bash");
    cmd.arg("-c").arg(command).current_dir(cwd);
    cmd.env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("COLUMNS", cols.to_string())
        .env("LINES", rows.to_string())
        .env_remove("TMUX")
        .env_remove("NVIM")
        .env_remove("TERM_PROGRAM");
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.stdin(Stdio::from(pty.slave.try_clone()?))
        .stdout(Stdio::from(pty.slave.try_clone()?))
        .stderr(Stdio::from(pty.slave));
    // SAFETY: setsid and ioctl are async-signal-safe; nothing here allocates.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().with_context(|| format!("spawn {command:?}"))?;
    Ok(Spawned { child, master: pty.master })
}

/// Tell the kernel side of the PTY its new size; the kernel sends SIGWINCH to
/// the foreground process group.
pub fn resize(master: &OwnedFd, cols: u16, rows: u16) -> Result<()> {
    let ws = winsize(cols, rows);
    // SAFETY: TIOCSWINSZ reads one Winsize from the pointer.
    let rc = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error()).context("TIOCSWINSZ");
    }
    Ok(())
}
