//! The MCP server: terminal sessions as tools.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine;
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::pty::Spec;
use crate::session::Session;
use crate::tool::{self, Action, UntilArg, parse_signal, timeout};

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

fn reply(result: Result<String, String>) -> CallToolResult {
    match result {
        Ok(out) => text(out),
        Err(e) => fail(e),
    }
}

/// Run blocking session work off the async executor.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.expect("blocking task panicked")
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
        let spec = Spec::shell(&args.command, cwd, env, cols, rows);
        let session = match Session::start(&name, spec, dir) {
            Ok(s) => s,
            Err(e) => return fail(format!("could not start: {e:#}")),
        };
        self.sessions.lock().unwrap().insert(name.clone(), session.clone());
        let limit = timeout(args.timeout_ms);
        blocking(move || reply(tool::started(&session, &until, limit))).await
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
        let steps = match tool::build_steps(args.actions) {
            Ok(s) => s,
            Err(e) => return fail(e),
        };
        let limit = timeout(args.timeout_ms);
        let mode = args.view.unwrap_or_else(|| "diff".into());
        blocking(move || reply(tool::act(&session, steps, &until, limit, &mode))).await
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
        blocking(move || reply(tool::wait_view(&session, &until, limit, &mode))).await
    }

    #[tool(description = "Show a session's screen now, without waiting: full, diff since you last \
        looked, or scrollback (text that scrolled off the top), optionally filtered by a regex.")]
    async fn term_view(&self, Parameters(args): Parameters<ViewArgs>) -> CallToolResult {
        let session = match self.get(&args.session) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let mode = args.mode.unwrap_or_else(|| "full".into());
        blocking(move || reply(tool::look(&session, &mode, args.lines, args.search.as_deref()))).await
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
            let (path, caption) = match tool::screenshot(&session, None) {
                Ok(done) => done,
                Err(e) => return fail(e),
            };
            let data = match std::fs::read(&path) {
                Ok(d) => d,
                Err(e) => return fail(format!("could not read {}: {e}", path.display())),
            };
            let encoded = base64::engine::general_purpose::STANDARD.encode(data);
            CallToolResult::success(vec![ContentBlock::image(encoded, "image/png"), ContentBlock::text(caption)])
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
                let state = tool::state(&s);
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
