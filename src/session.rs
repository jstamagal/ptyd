//! One terminal session: a program on a PTY and the Ghostty emulator that
//! reads it. A dedicated thread owns the emulator (its handles are `!Send`),
//! drains the PTY continuously, answers terminal queries, encodes input from
//! the program's current modes, and records an asciicast.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Child;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use libghostty_vt::fmt::{Format, Formatter, FormatterOptions};
use libghostty_vt::key::{self, Mods};
use libghostty_vt::mouse;
use libghostty_vt::render::{CellIterator, RowIterator};
use libghostty_vt::screen::{CellContentTag, CellWide};
use libghostty_vt::style::{RgbColor, StyleColor, Underline};
use libghostty_vt::terminal::{ColorScheme, Mode, SizeReportSize};
use libghostty_vt::{RenderState, Terminal, TerminalOptions};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

use crate::keys::Chord;
use crate::procstate::{self, Foreground};
use crate::pty::{self, Spec};
use crate::screen::{CellInfo, Rgb, Snapshot};

const DEFAULT_FG: RgbColor = RgbColor { r: 0xdd, g: 0xdd, b: 0xdd };
const DEFAULT_BG: RgbColor = RgbColor { r: 0x10, g: 0x10, b: 0x14 };
const SCROLLBACK_LINES: usize = 10_000;
/// Gap after a lone Escape so programs with an escape-sequence timeout (vim,
/// readline, ncurses) see it as Escape and not the start of Alt-<key>.
const ESCAPE_GAP: Duration = Duration::from_millis(120);
const KEY_GAP: Duration = Duration::from_millis(8);

/// Facts the session thread publishes for waiters, without a round trip.
#[derive(Debug)]
pub struct Live {
    pub last_output: Instant,
    /// Start times of recent output bursts (output separated by >20 ms).
    pub bursts: VecDeque<Instant>,
    pub bytes_out: u64,
    pub sync_output: bool,
    /// "exit 0", "killed by SIGKILL", once the program has ended.
    pub exit: Option<String>,
    pub hung_up: bool,
    pub thread_done: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Button {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Debug)]
pub enum Op {
    Text(String),
    Key(Chord),
    Paste(String),
    Click { row: u16, col: u16, button: Button, count: u8 },
    Scroll { row: u16, col: u16, up: bool, count: u16 },
    Resize { cols: u16, rows: u16 },
    Pause(Duration),
}

enum Cmd {
    Input(Vec<Op>, mpsc::Sender<Result<(), String>>),
    Snapshot(mpsc::Sender<Snapshot>),
    Scrollback(mpsc::Sender<String>),
    Stop(Signal, mpsc::Sender<()>),
}

pub struct Session {
    pub name: String,
    pub command: String,
    pub cwd: PathBuf,
    pub pid: i32,
    pub dir: PathBuf,
    pub started: Instant,
    pub live: Arc<Mutex<Live>>,
    master: Arc<OwnedFd>,
    tx: mpsc::Sender<Cmd>,
    wake: OwnedFd,
    /// Rows the caller saw last, for diffs.
    pub last_lines: Mutex<Option<Vec<String>>>,
    pub screenshots: Mutex<u32>,
}

impl Session {
    /// Run `spec` on a new PTY; the recording and screenshots go in `dir`.
    pub fn start(name: &str, spec: Spec, dir: PathBuf) -> Result<Arc<Session>> {
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let spawned = pty::spawn(&spec)?;
        let Spec { command, cwd, cols, rows, .. } = spec;
        let pid = spawned.child.id() as i32;
        let master = Arc::new(spawned.master);
        let (wake_r, wake_w) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC | nix::fcntl::OFlag::O_NONBLOCK)?;
        let (tx, rx) = mpsc::channel();
        let now = Instant::now();
        let live = Arc::new(Mutex::new(Live {
            last_output: now,
            bursts: VecDeque::new(),
            bytes_out: 0,
            sync_output: false,
            exit: None,
            hung_up: false,
            thread_done: false,
        }));
        let cast = open_cast(&dir.join("session.cast"), cols, rows, &command);
        let thread = Worker {
            master: master.clone(),
            child: spawned.child,
            rx,
            wake: wake_r,
            live: live.clone(),
            cols,
            rows,
            cast,
            started: now,
        };
        std::thread::Builder::new()
            .name(format!("ptyd-{name}"))
            .spawn(move || thread.run())
            .context("spawn session thread")?;
        Ok(Arc::new(Session {
            name: name.to_string(),
            command,
            cwd,
            pid,
            dir,
            started: now,
            live,
            master,
            tx,
            wake: wake_w,
            last_lines: Mutex::new(None),
            screenshots: Mutex::new(0),
        }))
    }

    fn send(&self, cmd: Cmd) -> Result<()> {
        self.tx.send(cmd).map_err(|_| anyhow!("session {} has shut down", self.name))?;
        let _ = nix::unistd::write(&self.wake, b"x");
        Ok(())
    }

    pub fn input(&self, ops: Vec<Op>) -> Result<()> {
        let total: Duration = ops
            .iter()
            .map(|op| match op {
                Op::Pause(d) => *d,
                _ => ESCAPE_GAP,
            })
            .sum();
        let (tx, rx) = mpsc::channel();
        self.send(Cmd::Input(ops, tx))?;
        match rx.recv_timeout(total + Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(anyhow!(e)),
            Err(_) => Err(anyhow!("input was not written within the time limit (is the program reading?)")),
        }
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let (tx, rx) = mpsc::channel();
        self.send(Cmd::Snapshot(tx))?;
        rx.recv_timeout(Duration::from_secs(5)).map_err(|_| anyhow!("no snapshot from session {}", self.name))
    }

    pub fn scrollback(&self) -> Result<String> {
        let (tx, rx) = mpsc::channel();
        self.send(Cmd::Scrollback(tx))?;
        rx.recv_timeout(Duration::from_secs(5)).map_err(|_| anyhow!("no scrollback from session {}", self.name))
    }

    pub fn foreground(&self) -> Option<Foreground> {
        procstate::foreground(&self.master, self.pid)
    }

    /// Send a signal to the foreground process group, as the tty would for ^C.
    pub fn signal(&self, sig: Signal) -> Result<()> {
        let pgrp = procstate::foreground_pgrp(&self.master).unwrap_or(self.pid);
        killpg(Pid::from_raw(pgrp), sig).with_context(|| format!("signal {sig} to group {pgrp}"))
    }

    pub fn stop(&self, sig: Signal) {
        let (tx, rx) = mpsc::channel();
        if self.send(Cmd::Stop(sig, tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(3));
        }
    }

    pub fn exit(&self) -> Option<String> {
        self.live.lock().unwrap().exit.clone()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let (tx, _rx) = mpsc::channel();
        let _ = self.send(Cmd::Stop(Signal::SIGHUP, tx));
    }
}

fn open_cast(path: &std::path::Path, cols: u16, rows: u16, command: &str) -> Option<File> {
    let mut file = File::create(path).ok()?;
    let header = serde_json::json!({
        "version": 2,
        "width": cols,
        "height": rows,
        "timestamp": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "title": command,
        "env": {"TERM": "xterm-256color"},
    });
    writeln!(file, "{header}").ok()?;
    Some(file)
}

/// Splits a byte stream into valid UTF-8 for the asciicast, carrying an
/// incomplete trailing sequence into the next chunk.
#[derive(Default)]
struct Utf8Carry(Vec<u8>);

impl Utf8Carry {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.0.extend_from_slice(bytes);
        match std::str::from_utf8(&self.0) {
            Ok(s) => {
                let out = s.to_string();
                self.0.clear();
                out
            }
            Err(e) if e.error_len().is_none() => {
                let keep = self.0.split_off(e.valid_up_to());
                let out = String::from_utf8_lossy(&self.0).into_owned();
                self.0 = keep;
                out
            }
            Err(_) => {
                let out = String::from_utf8_lossy(&self.0).into_owned();
                self.0.clear();
                out
            }
        }
    }
}

struct Worker {
    master: Arc<OwnedFd>,
    child: Child,
    rx: mpsc::Receiver<Cmd>,
    wake: OwnedFd,
    live: Arc<Mutex<Live>>,
    cols: u16,
    rows: u16,
    cast: Option<File>,
    started: Instant,
}

struct InputWait {
    /// Number of ops that must be done before replying.
    target: u64,
    reply: mpsc::Sender<Result<(), String>>,
    errors: Vec<String>,
}

fn colour_name(index: u8) -> String {
    const NAMES: [&str; 16] = [
        "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
        "bright-black", "bright-red", "bright-green", "bright-yellow", "bright-blue",
        "bright-magenta", "bright-cyan", "bright-white",
    ];
    NAMES.get(index as usize).map(|s| s.to_string()).unwrap_or_else(|| format!("colour{index}"))
}

fn style_colour(c: StyleColor) -> Option<String> {
    match c {
        StyleColor::None => None,
        StyleColor::Palette(p) => Some(colour_name(p.0)),
        StyleColor::Rgb(rgb) => Some(format!("#{:02x}{:02x}{:02x}", rgb.r, rgb.g, rgb.b)),
    }
}

fn rgb(c: RgbColor) -> Rgb {
    (c.r, c.g, c.b)
}

impl Worker {
    fn record(&mut self, kind: &str, data: &str) {
        if data.is_empty() {
            return;
        }
        if let Some(file) = self.cast.as_mut() {
            let t = self.started.elapsed().as_secs_f64();
            let _ = writeln!(file, "{}", serde_json::json!([t, kind, data]));
        }
    }

    fn run(mut self) {
        let replies: RefCell<Vec<u8>> = RefCell::new(Vec::new());
        let events: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let result = self.run_inner(&replies, &events);
        if let Err(e) = result {
            eprintln!("ptyd: session thread failed: {e:#}");
        }
        let _ = killpg(Pid::from_raw(self.child.id() as i32), Signal::SIGKILL);
        let _ = self.child.try_wait();
        self.live.lock().unwrap().thread_done = true;
    }

    fn run_inner(&mut self, replies: &RefCell<Vec<u8>>, events: &RefCell<Vec<String>>) -> Result<()> {
        let mut term = Terminal::new(TerminalOptions {
            cols: self.cols,
            rows: self.rows,
            max_scrollback: SCROLLBACK_LINES,
        })?;
        term.set_default_fg_color(Some(DEFAULT_FG))?;
        term.set_default_bg_color(Some(DEFAULT_BG))?;
        term.set_default_cursor_color(Some(DEFAULT_FG))?;
        term.on_pty_write(|_, data| replies.borrow_mut().extend_from_slice(data))?
            .on_bell(|_| events.borrow_mut().push("bell".into()))?
            .on_title_changed(|t| {
                events.borrow_mut().push(format!("title {:?}", t.title().unwrap_or("")));
            })?
            .on_xtversion(|_| Some("ptyd (libghostty-vt)"))?
            .on_size(|t| {
                Some(SizeReportSize {
                    rows: t.rows().unwrap_or(24),
                    columns: t.cols().unwrap_or(80),
                    cell_width: pty::CELL_WIDTH as u32,
                    cell_height: pty::CELL_HEIGHT as u32,
                })
            })?
            .on_color_scheme(|_| Some(ColorScheme::Dark))?
            .on_clipboard_write(|_, write| {
                let text: Vec<String> = write
                    .contents()
                    .filter(|c| c.mime.starts_with("text"))
                    .map(|c| c.data.to_string())
                    .collect();
                events.borrow_mut().push(format!("clipboard {:?}", text.join("")));
                Ok(())
            })?;

        let mut render = RenderState::new()?;
        let mut row_iter = RowIterator::new()?;
        let mut cell_iter = CellIterator::new()?;
        let mut key_encoder = key::Encoder::new()?;
        let mut mouse_encoder = mouse::Encoder::new()?;

        let mut out: VecDeque<u8> = VecDeque::new();
        let mut ops: VecDeque<(Instant, Op)> = VecDeque::new();
        let mut ops_scheduled: u64 = 0;
        let mut ops_done: u64 = 0;
        let mut next_free = Instant::now();
        let mut waits: VecDeque<InputWait> = VecDeque::new();
        let mut hung_up = false;
        let mut exited = false;
        let mut carry_out = Utf8Carry::default();
        let mut buf = vec![0u8; 65536];
        let mut wake_buf = [0u8; 64];

        loop {
            let now = Instant::now();

            // Due input, encoded against the terminal state at send time.
            while ops.front().is_some_and(|(due, _)| *due <= now) {
                let (_, op) = ops.pop_front().unwrap();
                let mut bytes = Vec::new();
                let res = self.encode(&mut term, &op, &mut key_encoder, &mut mouse_encoder, &mut bytes);
                if let Err(e) = res
                    && let Some(w) = waits.iter_mut().find(|w| w.target > ops_done) {
                        w.errors.push(e);
                    }
                if !bytes.is_empty() {
                    let shown = String::from_utf8_lossy(&bytes).into_owned();
                    self.record("i", &shown);
                    out.extend(bytes);
                }
                ops_done += 1;
            }

            if !out.is_empty() && !hung_up {
                let (front, _) = out.as_slices();
                match nix::unistd::write(self.master.as_fd(), front) {
                    Ok(n) => {
                        out.drain(..n);
                    }
                    Err(Errno::EAGAIN) | Err(Errno::EINTR) => {}
                    Err(_) => hung_up = true,
                }
            }
            if hung_up {
                out.clear();
            }
            if out.is_empty() {
                while waits.front().is_some_and(|w| w.target <= ops_done) {
                    let w = waits.pop_front().unwrap();
                    let res = if w.errors.is_empty() { Ok(()) } else { Err(w.errors.join("; ")) };
                    let _ = w.reply.send(res);
                }
            }

            if !exited
                && let Ok(Some(status)) = self.child.try_wait() {
                    exited = true;
                    let desc = match (status.code(), status.signal()) {
                        (Some(code), _) => format!("exit {code}"),
                        (None, Some(sig)) => format!(
                            "killed by {}",
                            Signal::try_from(sig).map(|s| s.as_str().to_string()).unwrap_or(sig.to_string())
                        ),
                        _ => "ended".to_string(),
                    };
                    self.live.lock().unwrap().exit = Some(desc);
                }

            let timeout_ms = match ops.front() {
                Some((due, _)) => due.saturating_duration_since(now).as_millis().min(100) as u16,
                None => 100,
            };
            let mut fds = vec![PollFd::new(self.wake.as_fd(), PollFlags::POLLIN)];
            if !hung_up {
                let mut flags = PollFlags::POLLIN;
                if !out.is_empty() {
                    flags |= PollFlags::POLLOUT;
                }
                fds.push(PollFd::new(self.master.as_fd(), flags));
            }
            match poll(&mut fds, PollTimeout::from(timeout_ms)) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(e) => return Err(e.into()),
            }
            let wake_ready = fds[0].revents().is_some_and(|r| r.contains(PollFlags::POLLIN));
            let master_ready = fds.get(1).and_then(|f| f.revents()).is_some_and(|r| {
                r.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR)
            });
            drop(fds);

            if master_ready {
                loop {
                    match nix::unistd::read(self.master.as_fd(), &mut buf) {
                        Ok(0) => {
                            hung_up = true;
                            break;
                        }
                        Ok(n) => {
                            term.vt_write(&buf[..n]);
                            let text = carry_out.push(&buf[..n]);
                            self.record("o", &text);
                            let sync = term.mode(Mode::SYNC_OUTPUT).unwrap_or(false);
                            let at = Instant::now();
                            let mut live = self.live.lock().unwrap();
                            if at.duration_since(live.last_output) > Duration::from_millis(20) {
                                live.bursts.push_back(at);
                                while live.bursts.front().is_some_and(|b| at.duration_since(*b) > Duration::from_secs(3)) {
                                    live.bursts.pop_front();
                                }
                            }
                            live.last_output = at;
                            live.bytes_out += n as u64;
                            live.sync_output = sync;
                            drop(live);
                            let answer = std::mem::take(&mut *replies.borrow_mut());
                            if !answer.is_empty() {
                                self.record("i", &String::from_utf8_lossy(&answer));
                                out.extend(answer);
                            }
                            if n < buf.len() {
                                break;
                            }
                        }
                        Err(Errno::EAGAIN) | Err(Errno::EINTR) => break,
                        Err(_) => {
                            hung_up = true;
                            break;
                        }
                    }
                }
                if hung_up {
                    self.live.lock().unwrap().hung_up = true;
                }
            }

            if wake_ready {
                while matches!(nix::unistd::read(self.wake.as_fd(), &mut wake_buf), Ok(n) if n > 0) {}
            }
            loop {
                match self.rx.try_recv() {
                    Ok(Cmd::Input(mut new_ops, reply)) => {
                        // A lone Escape last: the program reads it as Escape
                        // only once its escape timeout passes, so the input
                        // is not done until then.
                        if matches!(new_ops.last(), Some(Op::Key(chord)) if chord.is_plain_escape()) {
                            new_ops.push(Op::Pause(ESCAPE_GAP));
                        }
                        let mut at = next_free.max(Instant::now());
                        for op in new_ops {
                            let gap = match &op {
                                Op::Pause(d) => *d,
                                Op::Key(chord) if chord.is_plain_escape() => ESCAPE_GAP,
                                _ => KEY_GAP,
                            };
                            ops.push_back((at, op));
                            ops_scheduled += 1;
                            at += gap;
                        }
                        next_free = at;
                        waits.push_back(InputWait { target: ops_scheduled, reply, errors: Vec::new() });
                    }
                    Ok(Cmd::Snapshot(reply)) => {
                        let snap = snapshot(&term, &mut render, &mut row_iter, &mut cell_iter, events)?;
                        let _ = reply.send(snap);
                    }
                    Ok(Cmd::Scrollback(reply)) => {
                        let opts = FormatterOptions::new().with_format(Format::Plain).with_trim(true).with_unwrap(true);
                        let text = Formatter::new(&term, opts)
                            .and_then(|mut f| f.format_alloc(None).map(|b| String::from_utf8_lossy(&b).into_owned()))
                            .unwrap_or_default();
                        let _ = reply.send(text);
                    }
                    Ok(Cmd::Stop(sig, reply)) => {
                        self.terminate(sig);
                        let _ = reply.send(());
                        return Ok(());
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.terminate(Signal::SIGHUP);
                        return Ok(());
                    }
                }
            }
        }
    }

    fn terminate(&mut self, sig: Signal) {
        let leader = Pid::from_raw(self.child.id() as i32);
        let fg = procstate::foreground_pgrp(&self.master);
        let _ = killpg(leader, sig);
        if let Some(fg) = fg {
            let _ = killpg(Pid::from_raw(fg), sig);
        }
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = killpg(leader, Signal::SIGKILL);
        if let Some(fg) = fg {
            let _ = killpg(Pid::from_raw(fg), Signal::SIGKILL);
        }
        let _ = self.child.wait();
    }

    fn encode(
        &mut self,
        term: &mut Terminal,
        op: &Op,
        key_encoder: &mut key::Encoder,
        mouse_encoder: &mut mouse::Encoder,
        bytes: &mut Vec<u8>,
    ) -> Result<(), String> {
        match op {
            Op::Pause(_) => {}
            Op::Text(text) => {
                let text = text.replace("\r\n", "\r").replace('\n', "\r");
                bytes.extend_from_slice(text.as_bytes());
            }
            Op::Paste(text) => {
                let bracketed = term.mode(Mode::BRACKETED_PASTE).unwrap_or(false);
                let mut data = text.clone().into_bytes();
                let mut outbuf = vec![0u8; data.len() * 2 + 32];
                let n = libghostty_vt::paste::encode(&mut data, bracketed, &mut outbuf)
                    .map_err(|e| format!("paste: {e}"))?;
                bytes.extend_from_slice(&outbuf[..n]);
            }
            Op::Key(chord) => {
                key_encoder.set_options_from_terminal(term);
                let mut event = key::Event::new().map_err(|e| e.to_string())?;
                event.set_action(key::Action::Press).set_key(chord.key).set_mods(chord.mods);
                if let Some(u) = chord.unshifted {
                    event.set_unshifted_codepoint(u);
                }
                event.set_utf8(chord.text.clone());
                if chord.mods.contains(Mods::SHIFT)
                    && chord.text.as_deref().is_some_and(|t| Some(t.chars().next().unwrap_or(' ')) != chord.unshifted)
                {
                    event.set_consumed_mods(Mods::SHIFT);
                }
                key_encoder.encode_to_vec(&event, bytes).map_err(|e| format!("key {}: {e}", chord.spec))?;
                if bytes.is_empty() {
                    let Some(text) = &chord.text else {
                        return Err(format!("key {} produces no input in the current mode", chord.spec));
                    };
                    if chord.mods.contains(Mods::ALT) {
                        bytes.push(0x1b);
                    }
                    bytes.extend_from_slice(text.as_bytes());
                }
            }
            Op::Click { row, col, button, count } => {
                if !term.is_mouse_tracking().unwrap_or(false) {
                    return Err("the program has not turned on mouse reporting; a click would do nothing".into());
                }
                let button = match button {
                    Button::Left => mouse::Button::Left,
                    Button::Middle => mouse::Button::Middle,
                    Button::Right => mouse::Button::Right,
                };
                self.prepare_mouse(term, mouse_encoder);
                for _ in 0..(*count).max(1) {
                    for action in [mouse::Action::Press, mouse::Action::Release] {
                        let mut event = mouse::Event::new().map_err(|e| e.to_string())?;
                        event.set_action(action).set_button(Some(button)).set_position(cell_position(*row, *col));
                        mouse_encoder.encode_to_vec(&event, bytes).map_err(|e| format!("click: {e}"))?;
                    }
                }
            }
            Op::Scroll { row, col, up, count } => {
                if !term.is_mouse_tracking().unwrap_or(false) {
                    // Without mouse reporting a wheel scrolls the terminal's own
                    // view, which a program never sees. Send arrow keys the way
                    // terminals do in the alternate screen (mode 1007).
                    let key = if *up { "up" } else { "down" };
                    let chord = crate::keys::parse(key).map_err(|e| e.to_string())?;
                    for _ in 0..(*count).max(1) {
                        self.encode(term, &Op::Key(chord.clone()), key_encoder, mouse_encoder, bytes)?;
                    }
                    return Ok(());
                }
                self.prepare_mouse(term, mouse_encoder);
                let button = if *up { mouse::Button::Four } else { mouse::Button::Five };
                for _ in 0..(*count).max(1) {
                    let mut event = mouse::Event::new().map_err(|e| e.to_string())?;
                    event.set_action(mouse::Action::Press).set_button(Some(button)).set_position(cell_position(*row, *col));
                    mouse_encoder.encode_to_vec(&event, bytes).map_err(|e| format!("scroll: {e}"))?;
                }
            }
            Op::Resize { cols, rows } => {
                pty::resize(&self.master, *cols, *rows).map_err(|e| e.to_string())?;
                term.resize(*cols, *rows, pty::CELL_WIDTH as u32, pty::CELL_HEIGHT as u32)
                    .map_err(|e| format!("resize: {e}"))?;
                self.cols = *cols;
                self.rows = *rows;
                if let Some(file) = self.cast.as_mut() {
                    let t = self.started.elapsed().as_secs_f64();
                    let _ = writeln!(file, "{}", serde_json::json!([t, "r", format!("{cols}x{rows}")]));
                }
            }
        }
        Ok(())
    }

    fn prepare_mouse(&self, term: &Terminal, encoder: &mut mouse::Encoder) {
        encoder.set_options_from_terminal(term);
        encoder.set_size(mouse::EncoderSize {
            screen_width: self.cols as u32 * pty::CELL_WIDTH as u32,
            screen_height: self.rows as u32 * pty::CELL_HEIGHT as u32,
            cell_width: pty::CELL_WIDTH as u32,
            cell_height: pty::CELL_HEIGHT as u32,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        });
    }
}

fn cell_position(row: u16, col: u16) -> mouse::Position {
    mouse::Position {
        x: col as f32 * pty::CELL_WIDTH as f32 + pty::CELL_WIDTH as f32 / 2.0,
        y: row as f32 * pty::CELL_HEIGHT as f32 + pty::CELL_HEIGHT as f32 / 2.0,
    }
}

fn snapshot<'a>(
    term: &Terminal<'a, '_>,
    render: &mut RenderState<'a>,
    row_iter: &mut RowIterator<'a>,
    cell_iter: &mut CellIterator<'a>,
    events: &RefCell<Vec<String>>,
) -> Result<Snapshot> {
    let snap = render.update(term)?;
    let colours = snap.colors()?;
    let default_fg = rgb(colours.foreground);
    let default_bg = rgb(colours.background);
    let mut out = Snapshot {
        cols: snap.cols()?,
        rows: snap.rows()?,
        style_names: vec![String::new()],
        default_fg,
        default_bg,
        ..Default::default()
    };
    let mut rows = row_iter.update(&snap)?;
    while let Some(row) = rows.next() {
        let mut cells_out = Vec::with_capacity(out.cols as usize);
        let mut line = String::new();
        let mut cells = cell_iter.update(row)?;
        while let Some(cell) = cells.next() {
            let raw = cell.raw_cell()?;
            let wide = raw.wide()?;
            let style = cell.style()?;
            let mut text: String = cell.graphemes()?.into_iter().collect();
            if wide == CellWide::SpacerTail {
                text.clear();
            } else if text.is_empty() {
                text.push(' ');
            }

            let mut name = Vec::new();
            if style.inverse {
                name.push("reverse".to_string());
            }
            if style.bold {
                name.push("bold".into());
            }
            if style.faint {
                name.push("faint".into());
            }
            if style.italic {
                name.push("italic".into());
            }
            if style.underline != Underline::None {
                name.push("underline".into());
            }
            if style.strikethrough {
                name.push("strike".into());
            }
            if style.blink {
                name.push("blink".into());
            }
            if style.invisible {
                name.push("invisible".into());
            }
            if let Some(fg) = style_colour(style.fg_color) {
                name.push(format!("fg={fg}"));
            }
            let bg = match (style_colour(style.bg_color), raw.content_tag()?) {
                (Some(bg), _) => Some(bg),
                (None, CellContentTag::BgColorPalette) => raw.bg_color_palette().ok().map(|p| colour_name(p.0)),
                (None, CellContentTag::BgColorRgb) => {
                    raw.bg_color_rgb().ok().map(|c| format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b))
                }
                _ => None,
            };
            if let Some(bg) = bg {
                name.push(format!("bg={bg}"));
            }
            let name = name.join(" ");
            let style_index = match out.style_names.iter().position(|n| *n == name) {
                Some(i) => i,
                None => {
                    out.style_names.push(name);
                    out.style_names.len() - 1
                }
            } as u16;

            let mut fg = cell.fg_color()?.map(rgb).unwrap_or(default_fg);
            let mut bgc = cell.bg_color()?.map(rgb).unwrap_or(default_bg);
            if style.inverse {
                std::mem::swap(&mut fg, &mut bgc);
            }
            if style.invisible {
                fg = bgc;
            }
            line.push_str(&text);
            cells_out.push(CellInfo {
                text,
                wide: wide == CellWide::Wide,
                fg,
                bg: bgc,
                bold: style.bold,
                italic: style.italic,
                faint: style.faint,
                underline: style.underline != Underline::None,
                strike: style.strikethrough,
                style: style_index,
            });
        }
        out.lines.push(line.trim_end().to_string());
        out.cells.push(cells_out);
    }
    out.cursor_visible = snap.cursor_visible()?;
    out.cursor = snap.cursor_viewport()?.map(|c| (c.y, c.x));

    out.title = term.title().unwrap_or("").to_string();
    out.pwd = term.pwd().unwrap_or("").to_string();
    if term.active_screen().is_ok_and(|s| s == libghostty_vt::screen::Screen::Alternate) {
        out.modes.push("alt-screen");
    }
    for (mode, name) in [
        (Mode::DECCKM, "app-cursor"),
        (Mode::KEYPAD_KEYS, "app-keypad"),
        (Mode::BRACKETED_PASTE, "paste"),
        (Mode::FOCUS_EVENT, "focus"),
        (Mode::SYNC_OUTPUT, "sync"),
    ] {
        if term.mode(mode).unwrap_or(false) {
            out.modes.push(name);
        }
    }
    if term.is_mouse_tracking().unwrap_or(false) {
        out.modes.push("mouse");
    }
    if term.kitty_keyboard_flags().is_ok_and(|f| !f.is_empty()) {
        out.modes.push("kitty-keys");
    }
    out.events = std::mem::take(&mut *events.borrow_mut());
    Ok(out)
}
