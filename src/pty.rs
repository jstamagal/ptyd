//! Spawning a program on a fresh PTY as the leader of its own session.

use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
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

/// What a session runs, where, and in which environment.
#[derive(Clone, Debug)]
pub struct Spec {
    /// The program and its arguments.
    pub argv: Vec<String>,
    /// The command as the session shows it in lists and its recording.
    pub command: String,
    pub cwd: PathBuf,
    /// The environment the program starts from; `None` inherits this
    /// process's.
    pub base_env: Option<Vec<(String, String)>>,
    /// Variables set last, over the base and the terminal's own.
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
}

impl Spec {
    /// `command` under `bash -c`, in this process's environment plus `env`.
    pub fn shell(command: &str, cwd: PathBuf, env: Vec<(String, String)>, cols: u16, rows: u16) -> Spec {
        Spec {
            argv: vec!["/bin/bash".into(), "-c".into(), command.into()],
            command: command.into(),
            cwd,
            base_env: None,
            env,
            cols,
            rows,
        }
    }
}

/// Run `spec` with the PTY slave as its controlling terminal, so ^C, ^Z, job
/// control and `/dev/tty` work as they do in a real terminal. Over the base
/// environment TERM, COLORTERM, COLUMNS and LINES describe this terminal and
/// TMUX, NVIM and TERM_PROGRAM are dropped; `spec.env` comes last.
pub fn spawn(spec: &Spec) -> Result<Spawned> {
    let (program, args) = spec.argv.split_first().context("empty argv")?;
    let pty = openpty(Some(&winsize(spec.cols, spec.rows)), None).context("openpty")?;
    for fd in [&pty.master, &pty.slave] {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).context("set FD_CLOEXEC")?;
    }
    let flags = OFlag::from_bits_truncate(fcntl(&pty.master, FcntlArg::F_GETFL)?);
    fcntl(&pty.master, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).context("set O_NONBLOCK")?;

    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(&spec.cwd);
    if let Some(base) = &spec.base_env {
        cmd.env_clear();
        cmd.envs(base.iter().map(|(k, v)| (k, v)));
    }
    cmd.env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("COLUMNS", spec.cols.to_string())
        .env("LINES", spec.rows.to_string())
        .env_remove("TMUX")
        .env_remove("NVIM")
        .env_remove("TERM_PROGRAM");
    cmd.envs(spec.env.iter().map(|(k, v)| (k, v)));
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
    let child = cmd.spawn().with_context(|| format!("run {program} for {:?}", spec.command))?;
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
