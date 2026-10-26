//! The MCP server: terminal sessions as tools.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use nix::sys::signal::Signal;
use regex::Regex;
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::keys;
use crate::session::{Button, Op, Session};
use crate::view::{self, Status};
use crate::wait::{self, Until};
use crate::render;

const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const MAX_TIMEOUT_MS: u64 = 600_000;

const INSTRUCTIONS: &str = "\
Drive terminal programs the way a person at a real terminal would. Every \
session is a real PTY with a controlling terminal, emulated by Ghostty's VT \
core: ^C, job control, /dev/tty, mouse, bracketed paste and terminal queries \
all work.

term_start runs a command and returns its screen once it is waiting for \
input. term_do types text, presses keys, pastes, clicks, scrolls, resizes or \
signals, then returns the rows that changed. term_screenshot returns a PNG \
when colour, alignment or layout matter.

Reading a screen: rows are numbered from 1. The status line says the \
foreground program, size, cursor (row,col), active modes, title, and why the \
wait ended (\"waiting for input\", \"busy\", \"timed out ... still drawing\", \
\"exit 0\"). `highlights` lists text drawn in an unusual style: reverse video \
there is usually the selected item or focused field.

Waiting: the default `until` is settle, which returns as soon as the program \
is idle and waiting for input, judged from the kernel, with no guessed \
sleep. A program waiting on the network also looks idle, so when you expect \
slow work (a model reply, a build), wait for text that shows it finished: \
until {\"text\": \"> \"} or {\"regex\": \"...\"}.";

#[derive(Debug, Deserialize, JsonSchema, Default)]
pub struct UntilArg {
    /// Wait until this text is on screen (or gone, with `gone`).
    pub text: Option<String>,
    /// Wait until this regex matches the screen text (or stops matching, with `gone`).
    pub regex: Option<String>,
    /// Wait for the text or regex to disappear instead.
    #[serde(default)]
    pub gone: bool,
    /// Wait until the program exits.
    #[serde(default)]
    pub exit: bool,
    /// Wait until this program (by process name, e.g. "bash") is in the foreground.
    pub foreground: Option<String>,
    /// Wait until there has been no output for this many milliseconds.
    pub quiet_ms: Option<u64>,
}

impl UntilArg {
    fn parse(arg: Option<UntilArg>) -> Result<Until, String> {
        let Some(u) = arg else { return Ok(Until::Settle) };
        if let Some(text) = u.text {
            return Ok(Until::Text { needle: text, gone: u.gone });
        }
        if let Some(re) = u.regex {
            let re = Regex::new(&re).map_err(|e| format!("bad regex: {e}"))?;
            return Ok(Until::Regex { re, gone: u.gone });
        }
        if u.exit {
            return Ok(Until::Exit);
        }
        if let Some(name) = u.foreground {
            return Ok(Until::Foreground(name));
        }
        if let Some(ms) = u.quiet_ms {
            return Ok(Until::Quiet(Duration::from_millis(ms)));
        }
        Ok(Until::Settle)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StartArgs {
    /// Shell command to run (passed to bash -c), e.g. "vim notes.txt" or "just run".
    pub command: String,
    /// Session name; defaults to t1, t2, ...
    pub name: Option<String>,
    /// Working directory; defaults to the server's.
    pub cwd: Option<String>,
    /// Width in columns (default 80).
    pub cols: Option<u16>,
    /// Height in rows (default 24).
    pub rows: Option<u16>,
    /// Extra environment variables.
    pub env: Option<HashMap<String, String>>,
    /// What to wait for before returning; default settle.
    pub until: Option<UntilArg>,
    /// Give up waiting after this many milliseconds (default 10000).
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClickArg {
    /// Row, counted from 1.
    pub row: Option<u16>,
    /// Column, counted from 1.
    pub col: Option<u16>,
    /// Click the middle of the first place this text appears instead.
    pub text: Option<String>,
    /// left (default), middle or right.
    pub button: Option<String>,
    /// 2 for a double click.
    pub count: Option<u8>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScrollArg {
    /// "up" or "down".
    pub direction: String,
    /// Wheel steps (default 3).
    pub count: Option<u16>,
    pub row: Option<u16>,
    pub col: Option<u16>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResizeArg {
    pub cols: u16,
    pub rows: u16,
}

/// One input step. Give exactly one field.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Action {
    /// Literal text, typed as is. A newline is Enter. Nothing in it is parsed.
    pub text: Option<String>,
    /// One key chord: "enter", "esc", "tab", "shift-tab", "ctrl-r", "alt-x", "C-x",
    /// "up", "pgdn", "f5", "ctrl-alt-delete", or a single character.
    pub key: Option<String>,
    /// Several chords pressed in order, e.g. ["down", "down", "enter"].
    pub keys: Option<Vec<String>>,
    /// Text pasted as one bracketed paste when the program supports it.
    pub paste: Option<String>,
    /// Mouse click.
    pub click: Option<ClickArg>,
    /// Mouse wheel.
    pub scroll: Option<ScrollArg>,
    /// Change the terminal size.
    pub resize: Option<ResizeArg>,
    /// Send a signal to the foreground program: INT, TERM, KILL, TSTP, QUIT, HUP, CONT, WINCH, USR1, USR2.
    pub signal: Option<String>,
    /// Pause this many milliseconds before the next step.
    pub pause_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DoArgs {
    pub session: String,
    /// Steps, in order.
    pub actions: Vec<Action>,
    /// What to wait for after the last step; default settle.
    pub until: Option<UntilArg>,
    pub timeout_ms: Option<u64>,
    /// "diff" (default: changed rows only), "full", or "none".
    pub view: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WaitArgs {
    pub session: String,
    pub until: Option<UntilArg>,
    pub timeout_ms: Option<u64>,
    /// "diff" (default), "full", or "none".
    pub view: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ViewArgs {
    pub session: String,
    /// "full" (default), "diff", or "scrollback" (everything that scrolled off, as plain text).
    pub mode: Option<String>,
    /// With scrollback: only the last N lines (default 200).
    pub lines: Option<usize>,
    /// With scrollback: only lines matching this regex.
    pub search: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SessionArg {
    pub session: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StopArgs {
    pub session: String,
    /// Signal sent first (default HUP); KILL follows if it does not exit.
    pub signal: Option<String>,
}

#[derive(Clone)]
pub struct Ptyd {
    sessions: Arc<Mutex<HashMap<String, Arc<Session>>>>,
    counter: Arc<Mutex<u32>>,
    state_dir: PathBuf,
    #[allow(dead_code, reason = "read by the tool_handler macro")]
    tool_router: ToolRouter<Self>,
}

fn text(s: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(s.into())])
}

fn fail(s: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(s.into())])
}

fn parse_signal(name: &str) -> Result<Signal, String> {
    let upper = name.trim().to_ascii_uppercase();
    let full = if upper.starts_with("SIG") { upper } else { format!("SIG{upper}") };
    full.parse::<Signal>().map_err(|_| format!("unknown signal {name:?}"))
}

fn timeout(ms: Option<u64>) -> Duration {
    Duration::from_millis(ms.unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS))
}

/// Run blocking session work off the async executor.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.expect("blocking task panicked")
}

fn render_view(session: &Session, outcome: &wait::Outcome, mode: &str) -> String {
    let exit = session.exit();
    let st = Status {
        name: &session.name,
        foreground: outcome.foreground.as_ref(),
        exit: exit.as_deref(),
        reason: Some(&outcome.reason),
    };
    let mut last = session.last_lines.lock().unwrap();
    let out = match mode {
        "none" => view::status(&outcome.snapshot, &st),
        "full" => view::full(&outcome.snapshot, &st),
        _ => view::diff(last.as_deref(), &outcome.snapshot, &st),
    };
    *last = Some(outcome.snapshot.lines.clone());
    out
}

fn build_ops(session: &Session, actions: Vec<Action>) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for (i, a) in actions.into_iter().enumerate() {
        let n = i + 1;
        let given = [
            a.text.is_some(),
            a.key.is_some(),
            a.keys.is_some(),
            a.paste.is_some(),
            a.click.is_some(),
            a.scroll.is_some(),
            a.resize.is_some(),
            a.signal.is_some(),
            a.pause_ms.is_some(),
        ]
        .iter()
        .filter(|g| **g)
        .count();
        if given != 1 {
            return Err(format!("action {n}: give exactly one of text, key, keys, paste, click, scroll, resize, signal, pause_ms"));
        }
        if let Some(t) = a.text {
            steps.push(Step::Op(Op::Text(t)));
        } else if let Some(k) = a.key {
            steps.push(Step::Op(Op::Key(keys::parse(&k).map_err(|e| format!("action {n}: {e}"))?)));
        } else if let Some(ks) = a.keys {
            for k in ks {
                steps.push(Step::Op(Op::Key(keys::parse(&k).map_err(|e| format!("action {n}: {e}"))?)));
            }
        } else if let Some(p) = a.paste {
            steps.push(Step::Op(Op::Paste(p)));
        } else if let Some(c) = a.click {
            let button = match c.button.as_deref().unwrap_or("left") {
                "left" => Button::Left,
                "middle" => Button::Middle,
                "right" => Button::Right,
                other => return Err(format!("action {n}: unknown button {other:?}")),
            };
            let count = c.count.unwrap_or(1);
            if let Some(t) = c.text {
                steps.push(Step::ClickText { text: t, button, count });
            } else {
                let (Some(row), Some(col)) = (c.row, c.col) else {
                    return Err(format!("action {n}: click needs row and col, or text"));
                };
                steps.push(Step::Op(Op::Click { row: row.saturating_sub(1), col: col.saturating_sub(1), button, count }));
            }
        } else if let Some(s) = a.scroll {
            let up = match s.direction.as_str() {
                "up" => true,
                "down" => false,
                other => return Err(format!("action {n}: scroll direction must be up or down, not {other:?}")),
            };
            steps.push(Step::Op(Op::Scroll {
                row: s.row.unwrap_or(1).saturating_sub(1),
                col: s.col.unwrap_or(1).saturating_sub(1),
                up,
                count: s.count.unwrap_or(3),
            }));
        } else if let Some(r) = a.resize {
            if r.cols == 0 || r.rows == 0 || r.cols > 500 || r.rows > 300 {
                return Err(format!("action {n}: size must be 1-500 cols by 1-300 rows"));
            }
            steps.push(Step::Op(Op::Resize { cols: r.cols, rows: r.rows }));
        } else if let Some(sig) = a.signal {
            steps.push(Step::Signal(parse_signal(&sig).map_err(|e| format!("action {n}: {e}"))?));
        } else if let Some(ms) = a.pause_ms {
            steps.push(Step::Op(Op::Pause(Duration::from_millis(ms.min(60_000)))));
        }
    }
    let _ = session;
    Ok(steps)
}

enum Step {
    Op(Op),
    ClickText { text: String, button: Button, count: u8 },
    Signal(Signal),
}

fn run_steps(session: &Session, steps: Vec<Step>) -> Result<(), String> {
    let mut batch = Vec::new();
    let flush = |batch: &mut Vec<Op>| -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }
        session.input(std::mem::take(batch)).map_err(|e| e.to_string())
    };
    for step in steps {
        match step {
            Step::Op(op) => batch.push(op),
            Step::ClickText { text, button, count } => {
                flush(&mut batch)?;
                let snap = session.snapshot().map_err(|e| e.to_string())?;
                let Some(&(row, first, last)) = snap.find(&text).first() else {
                    return Err(format!("click: {text:?} is not on screen"));
                };
                batch.push(Op::Click { row, col: (first + last) / 2, button, count });
            }
            Step::Signal(sig) => {
                flush(&mut batch)?;
                session.signal(sig).map_err(|e| e.to_string())?;
            }
        }
    }
    flush(&mut batch)
}

impl Ptyd {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            counter: Arc::new(Mutex::new(0)),
            state_dir,
            tool_router: Self::tool_router(),
        }
    }

    fn get(&self, name: &str) -> Result<Arc<Session>, CallToolResult> {
        self.sessions.lock().unwrap().get(name).cloned().ok_or_else(|| {
            let names: Vec<String> = self.sessions.lock().unwrap().keys().cloned().collect();
            fail(format!("no session {name:?}; running: {}", if names.is_empty() { "none".into() } else { names.join(", ") }))
        })
    }
}

#[tool_router]
impl Ptyd {
    #[tool(description = "Start a program in a new terminal session and return its screen once it is \
        waiting for input (or `until` is met). Also returns the session's recording directory.")]
    async fn term_start(&self, Parameters(args): Parameters<StartArgs>) -> CallToolResult {
        let until = match UntilArg::parse(args.until) {
            Ok(u) => u,
            Err(e) => return fail(e),
        };
        let name = match args.name {
            Some(n) if !n.trim().is_empty() => n.trim().to_string(),
            _ => {
                let mut c = self.counter.lock().unwrap();
                loop {
                    *c += 1;
                    let n = format!("t{c}");
                    if !self.sessions.lock().unwrap().contains_key(&n) {
                        break n;
                    }
                }
            }
        };
        if self.sessions.lock().unwrap().contains_key(&name) {
            return fail(format!("session {name:?} already exists; stop it or pick another name"));
        }
        let cwd = match args.cwd {
            Some(c) => PathBuf::from(shellexpand(&c)),
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        };
        if !cwd.is_dir() {
            return fail(format!("no such directory: {}", cwd.display()));
        }
        let cols = args.cols.unwrap_or(80).clamp(10, 500);
        let rows = args.rows.unwrap_or(24).clamp(3, 300);
        let env: Vec<(String, String)> = args.env.unwrap_or_default().into_iter().collect();
        let stamp = chrono_stamp();
        let dir = self.state_dir.join(format!("{stamp}-{}-{name}", std::process::id()));
        let session = match Session::start(&name, &args.command, cwd, &env, cols, rows, dir) {
            Ok(s) => s,
            Err(e) => return fail(format!("could not start: {e:#}")),
        };
        self.sessions.lock().unwrap().insert(name.clone(), session.clone());
        let limit = timeout(args.timeout_ms);
        blocking(move || match wait::wait(&session, &until, limit) {
            Ok(outcome) => {
                let mut out = render_view(&session, &outcome, "full");
                out.push_str(&format!("recording: {}\n", session.dir.join("session.cast").display()));
                text(out)
            }
            Err(e) => fail(format!("{e:#}")),
        })
        .await
    }

    #[tool(description = "Send input to a session, in order: text, keys, paste, mouse click or \
        scroll, resize, signal, pause. Then wait (default: until the program settles) and return \
        the rows that changed.")]
    async fn term_do(&self, Parameters(args): Parameters<DoArgs>) -> CallToolResult {
        let session = match self.get(&args.session) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let until = match UntilArg::parse(args.until) {
            Ok(u) => u,
            Err(e) => return fail(e),
        };
        let steps = match build_ops(&session, args.actions) {
            Ok(s) => s,
            Err(e) => return fail(e),
        };
        let limit = timeout(args.timeout_ms);
        let mode = args.view.unwrap_or_else(|| "diff".into());
        blocking(move || {
            if let Some(exit) = session.exit() {
                if session.live.lock().unwrap().hung_up {
                    return fail(format!("session {} has ended ({exit}); input goes nowhere", session.name));
                }
            }
            let sent = run_steps(&session, steps);
            match wait::wait(&session, &until, limit) {
                Ok(outcome) => {
                    let out = render_view(&session, &outcome, &mode);
                    match sent {
                        Ok(()) => text(out),
                        Err(e) => fail(format!("input error: {e}\n{out}")),
                    }
                }
                Err(e) => fail(format!("{e:#}")),
            }
        })
        .await
    }

    #[tool(description = "Wait for a session to reach a state (settle, text, regex, exit, foreground \
        program, quiet) without sending input, then return what changed.")]
    async fn term_wait(&self, Parameters(args): Parameters<WaitArgs>) -> CallToolResult {
        let session = match self.get(&args.session) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let until = match UntilArg::parse(args.until) {
            Ok(u) => u,
            Err(e) => return fail(e),
        };
        let limit = timeout(args.timeout_ms);
        let mode = args.view.unwrap_or_else(|| "diff".into());
        blocking(move || match wait::wait(&session, &until, limit) {
            Ok(outcome) => text(render_view(&session, &outcome, &mode)),
            Err(e) => fail(format!("{e:#}")),
        })
        .await
    }

    #[tool(description = "Show a session's screen now, without waiting: full, diff since you last \
        looked, or scrollback (text that scrolled off the top), optionally filtered by a regex.")]
    async fn term_view(&self, Parameters(args): Parameters<ViewArgs>) -> CallToolResult {
        let session = match self.get(&args.session) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let mode = args.mode.unwrap_or_else(|| "full".into());
        blocking(move || {
            if mode == "scrollback" {
                let all = match session.scrollback() {
                    Ok(t) => t,
                    Err(e) => return fail(format!("{e:#}")),
                };
                let mut lines: Vec<&str> = all.lines().collect();
                if let Some(pattern) = &args.search {
                    let re = match Regex::new(pattern) {
                        Ok(r) => r,
                        Err(e) => return fail(format!("bad regex: {e}")),
                    };
                    lines.retain(|l| re.is_match(l));
                }
                let n = args.lines.unwrap_or(200);
                let skip = lines.len().saturating_sub(n);
                let total = lines.len();
                let mut out = format!("[{}] {} lines", session.name, total);
                if skip > 0 {
                    out.push_str(&format!(", showing the last {n}"));
                }
                out.push('\n');
                for l in &lines[skip..] {
                    out.push_str(l);
                    out.push('\n');
                }
                return text(out);
            }
            let snapshot = match session.snapshot() {
                Ok(s) => s,
                Err(e) => return fail(format!("{e:#}")),
            };
            let outcome = wait::Outcome {
                met: true,
                reason: String::new(),
                elapsed: Duration::ZERO,
                foreground: session.foreground(),
                snapshot,
            };
            let exit = session.exit();
            let st = Status {
                name: &session.name,
                foreground: outcome.foreground.as_ref(),
                exit: exit.as_deref(),
                reason: outcome.foreground.as_ref().map(|f| f.activity.as_str()),
            };
            let mut last = session.last_lines.lock().unwrap();
            let out = if mode == "diff" {
                view::diff(last.as_deref(), &outcome.snapshot, &st)
            } else {
                view::full(&outcome.snapshot, &st)
            };
            *last = Some(outcome.snapshot.lines.clone());
            text(out)
        })
        .await
    }

    #[tool(description = "Take a PNG screenshot of a session's screen as the terminal draws it: \
        colours, bold, underline, wide characters, cursor (yellow box). Use it to judge layout, \
        alignment, colour and clipping. Saved in the session's directory too.")]
    async fn term_screenshot(&self, Parameters(args): Parameters<SessionArg>) -> CallToolResult {
        let session = match self.get(&args.session) {
            Ok(s) => s,
            Err(e) => return e,
        };
        blocking(move || {
            let snap = match session.snapshot() {
                Ok(s) => s,
                Err(e) => return fail(format!("{e:#}")),
            };
            let n = {
                let mut n = session.screenshots.lock().unwrap();
                *n += 1;
                *n
            };
            let path = session.dir.join(format!("screen-{n:03}.png"));
            if let Err(e) = render::png(&snap, &path) {
                return fail(format!("could not render: {e:#}"));
            }
            let data = match std::fs::read(&path) {
                Ok(d) => d,
                Err(e) => return fail(format!("could not read {}: {e}", path.display())),
            };
            let encoded = base64::engine::general_purpose::STANDARD.encode(data);
            CallToolResult::success(vec![
                ContentBlock::image(encoded, "image/png"),
                ContentBlock::text(format!("[{}] {}x{} screenshot saved to {}", session.name, snap.cols, snap.rows, path.display())),
            ])
        })
        .await
    }

    #[tool(description = "List terminal sessions with their command, foreground program, state and recording directory.")]
    async fn term_list(&self) -> CallToolResult {
        let sessions: Vec<Arc<Session>> = self.sessions.lock().unwrap().values().cloned().collect();
        blocking(move || {
            if sessions.is_empty() {
                return text("no sessions");
            }
            let mut out = String::new();
            let mut sorted = sessions;
            sorted.sort_by(|a, b| a.name.cmp(&b.name));
            for s in sorted {
                let state = match s.exit() {
                    Some(e) => e,
                    None => match s.foreground() {
                        Some(f) => format!("fg {} {}", f.comm, f.activity.as_str()),
                        None => "running".into(),
                    },
                };
                out.push_str(&format!(
                    "{}  {}  [{}]  up {:.0}s  {}\n",
                    s.name,
                    s.command,
                    state,
                    s.started.elapsed().as_secs_f64(),
                    s.dir.display()
                ));
            }
            text(out)
        })
        .await
    }

    #[tool(description = "Stop a session: signal its processes (default HUP, then KILL) and forget it. Its recording stays on disk.")]
    async fn term_stop(&self, Parameters(args): Parameters<StopArgs>) -> CallToolResult {
        let sig = match parse_signal(args.signal.as_deref().unwrap_or("HUP")) {
            Ok(s) => s,
            Err(e) => return fail(e),
        };
        let session = match self.sessions.lock().unwrap().remove(&args.session) {
            Some(s) => s,
            None => return fail(format!("no session {:?}", args.session)),
        };
        blocking(move || {
            let before = session.exit();
            session.stop(sig);
            let how = before.unwrap_or_else(|| format!("stopped with {sig}"));
            text(format!("[{}] {how}; recording kept in {}", session.name, session.dir.display()))
        })
        .await
    }
}

#[tool_handler]
impl ServerHandler for Ptyd {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ptyd", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

fn shellexpand(path: &str) -> String {
    match path.strip_prefix("~") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            format!("{}{rest}", std::env::var("HOME").unwrap_or_default())
        }
        _ => path.to_string(),
    }
}

fn chrono_stamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}
