//! One session over JSON lines, for a program that drives the engine
//! directly rather than as an MCP client (js runs it as `js-term`). The
//! first request starts the session; each request is one line and gets one
//! reply line, in order. A `stop` request or the end of input stops the
//! session, and the process ends.
//!
//! Requests (fields in `[]` may be left out):
//!
//! ```text
//! {"start": {"argv": [..], "command", "cwd", ["env": {..}], ["set_env": {..}], ["name"],
//!            ["cols"], ["rows"], "dir", ["until"], ["timeout_ms"]}}
//! {"do": {"actions": [..], ["until"], ["timeout_ms"], ["view"]}}
//! {"wait": {["until"], ["timeout_ms"], ["view"]}}
//! {"view": {["mode"], ["lines"], ["search"]}}
//! {"screenshot": {["path"]}}
//! {"status": {}}
//! {"stop": {["signal"]}}
//! ```
//!
//! `env` is the whole environment the program starts from (without it, this
//! process's); `set_env` goes on top. `actions`, `until` and `view` are the
//! MCP tools' (`tool::Action`, `tool::UntilArg`, "diff" | "full" | "none").
//! Every reply is `{"ok", "text", "exit"}`: `exit` is how the program ended
//! ("exit 0", "killed by SIGKILL") or null while it runs. `start` adds
//! `pid`, the session leader; `screenshot` adds `path`.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use nix::sys::signal::Signal;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::pty::Spec;
use crate::session::Session;
use crate::tool::{self, Action, UntilArg, parse_signal, timeout};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    argv: Vec<String>,
    command: Option<String>,
    cwd: PathBuf,
    env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    set_env: BTreeMap<String, String>,
    name: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
    dir: PathBuf,
    until: Option<UntilArg>,
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Start(Start),
    Do {
        actions: Vec<Action>,
        until: Option<UntilArg>,
        timeout_ms: Option<u64>,
        view: Option<String>,
    },
    Wait {
        until: Option<UntilArg>,
        timeout_ms: Option<u64>,
        view: Option<String>,
    },
    View {
        mode: Option<String>,
        lines: Option<usize>,
        search: Option<String>,
    },
    Screenshot {
        path: Option<PathBuf>,
    },
    Status {},
    Stop {
        signal: Option<String>,
    },
}

fn reply(session: Option<&Session>, result: Result<String, String>) -> Value {
    let exit = session.and_then(Session::exit);
    match result {
        Ok(text) => json!({"ok": true, "text": text, "exit": exit}),
        Err(text) => json!({"ok": false, "text": text, "exit": exit}),
    }
}

fn start(args: Start) -> Result<(Arc<Session>, Value), String> {
    if !args.cwd.is_dir() {
        return Err(format!("no such directory: {}", args.cwd.display()));
    }
    let until = UntilArg::parse(args.until)?;
    let command = args.command.unwrap_or_else(|| args.argv.join(" "));
    let spec = Spec {
        argv: args.argv,
        command,
        cwd: args.cwd,
        base_env: args.env.map(|env| env.into_iter().collect()),
        env: args.set_env.into_iter().collect(),
        cols: args.cols.unwrap_or(80).clamp(10, 500),
        rows: args.rows.unwrap_or(24).clamp(3, 300),
    };
    let name = args.name.unwrap_or_else(|| "main".into());
    let session = Session::start(&name, spec, args.dir).map_err(|e| format!("could not start: {e:#}"))?;
    let mut out = reply(Some(&session), tool::started(&session, &until, timeout(args.timeout_ms)));
    out["pid"] = json!(session.pid);
    Ok((session, out))
}

/// Run one request against the started session; true when it stopped it.
fn handle(session: &Session, request: Request) -> (Value, bool) {
    let result = match request {
        Request::Start(_) => Err("the session has started already; one session per process".into()),
        Request::Do { actions, until, timeout_ms, view } => UntilArg::parse(until).and_then(|until| {
            let steps = tool::build_steps(actions)?;
            tool::act(session, steps, &until, timeout(timeout_ms), view.as_deref().unwrap_or("diff"))
        }),
        Request::Wait { until, timeout_ms, view } => UntilArg::parse(until).and_then(|until| {
            tool::wait_view(session, &until, timeout(timeout_ms), view.as_deref().unwrap_or("diff"))
        }),
        Request::View { mode, lines, search } => {
            tool::look(session, mode.as_deref().unwrap_or("full"), lines, search.as_deref())
        }
        Request::Screenshot { path } => match tool::screenshot(session, path.as_deref()) {
            Ok((path, caption)) => {
                let mut out = reply(Some(session), Ok(caption));
                out["path"] = json!(path);
                return (out, false);
            }
            Err(e) => Err(e),
        },
        Request::Status {} => Ok(tool::state(session)),
        Request::Stop { signal } => {
            let sig = match parse_signal(signal.as_deref().unwrap_or("HUP")) {
                Ok(sig) => sig,
                Err(e) => return (reply(Some(session), Err(e)), false),
            };
            let how = session.exit().unwrap_or_else(|| format!("stopped with {sig}"));
            session.stop(sig);
            return (reply(Some(session), Ok(format!("[{}] {how}", session.name))), true);
        }
    };
    (reply(Some(session), result), false)
}

fn write_line(output: &mut impl Write, value: &Value) -> std::io::Result<()> {
    writeln!(output, "{value}")?;
    output.flush()
}

/// Serve one session: requests from `input`, replies to `output`.
pub fn serve(input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
    let mut session: Option<Arc<Session>> = None;
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                write_line(&mut output, &reply(session.as_deref(), Err(format!("bad request: {e}"))))?;
                continue;
            }
        };
        let value = match (&session, request) {
            (None, Request::Start(args)) => match start(args) {
                Ok((started, value)) => {
                    session = Some(started);
                    value
                }
                Err(e) => reply(None, Err(e)),
            },
            (None, _) => reply(None, Err("no session yet: the first request is start".into())),
            (Some(s), request) => {
                let (value, stopped) = handle(s, request);
                if stopped {
                    return write_line(&mut output, &value);
                }
                value
            }
        };
        write_line(&mut output, &value)?;
    }
    if let Some(s) = session {
        s.stop(Signal::SIGHUP);
    }
    Ok(())
}

/// `serve` on stdin and stdout, for a binary's `main`.
pub fn main() -> ExitCode {
    match serve(std::io::stdin().lock(), std::io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ptyd: {e}");
            ExitCode::FAILURE
        }
    }
}
