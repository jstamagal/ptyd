//! What the terminal tools do, whatever carries them: MCP (`server.rs`) or
//! JSON lines (`stdio.rs`). Arguments arrive as these serde types; results
//! are the text a model reads, and an error is a message for it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::sys::signal::Signal;
use regex::Regex;
use serde::Deserialize;

use crate::keys;
use crate::render;
use crate::session::{Button, Op, Session};
use crate::view::{self, Status};
use crate::wait::{self, Until};

pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;
pub const MAX_TIMEOUT_MS: u64 = 600_000;

#[derive(Debug, Deserialize, Default)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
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
    pub fn parse(arg: Option<UntilArg>) -> Result<Until, String> {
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

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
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

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ScrollArg {
    /// "up" or "down".
    pub direction: String,
    /// Wheel steps (default 3).
    pub count: Option<u16>,
    pub row: Option<u16>,
    pub col: Option<u16>,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ResizeArg {
    pub cols: u16,
    pub rows: u16,
}

/// One input step. Give exactly one field.
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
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

pub fn parse_signal(name: &str) -> Result<Signal, String> {
    let upper = name.trim().to_ascii_uppercase();
    let full = if upper.starts_with("SIG") { upper } else { format!("SIG{upper}") };
    full.parse::<Signal>().map_err(|_| format!("unknown signal {name:?}"))
}

pub fn timeout(ms: Option<u64>) -> Duration {
    Duration::from_millis(ms.unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS))
}

/// An action ready to run: input for the session thread, or something that
/// needs the screen or the process group first.
pub enum Step {
    Op(Op),
    ClickText { text: String, button: Button, count: u8 },
    Signal(Signal),
}

pub fn build_steps(actions: Vec<Action>) -> Result<Vec<Step>, String> {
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
            return Err(format!(
                "action {n}: give exactly one of text, key, keys, paste, click, scroll, resize, signal, pause_ms"
            ));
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
                steps.push(Step::Op(Op::Click {
                    row: row.saturating_sub(1),
                    col: col.saturating_sub(1),
                    button,
                    count,
                }));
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
    Ok(steps)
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

/// The screen as `mode` asks ("full", "diff" or "none"), with the status
/// line; the rows become the baseline of the next diff.
pub fn render_view(session: &Session, outcome: &wait::Outcome, mode: &str) -> String {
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

/// Wait for a new session and show its whole screen and its recording.
pub fn started(session: &Session, until: &Until, limit: Duration) -> Result<String, String> {
    let outcome = wait::wait(session, until, limit).map_err(|e| format!("{e:#}"))?;
    let mut out = render_view(session, &outcome, "full");
    out.push_str(&format!("recording: {}\n", session.dir.join("session.cast").display()));
    Ok(out)
}

/// Send `steps`, wait for `until`, show the screen as `mode` asks. An input
/// error comes back with the screen after it.
pub fn act(session: &Session, steps: Vec<Step>, until: &Until, limit: Duration, mode: &str) -> Result<String, String> {
    if let Some(exit) = session.exit()
        && session.live.lock().unwrap().hung_up
    {
        return Err(format!("session {} has ended ({exit}); input goes nowhere", session.name));
    }
    let sent = run_steps(session, steps);
    let outcome = wait::wait(session, until, limit).map_err(|e| format!("{e:#}"))?;
    let out = render_view(session, &outcome, mode);
    match sent {
        Ok(()) => Ok(out),
        Err(e) => Err(format!("input error: {e}\n{out}")),
    }
}

/// Wait for `until` without input, then show the screen as `mode` asks.
pub fn wait_view(session: &Session, until: &Until, limit: Duration, mode: &str) -> Result<String, String> {
    let outcome = wait::wait(session, until, limit).map_err(|e| format!("{e:#}"))?;
    Ok(render_view(session, &outcome, mode))
}

/// The screen now, without waiting: "full", "diff" since the last look, or
/// "scrollback" (the last `lines` lines of everything, `search` filtering).
pub fn look(session: &Session, mode: &str, lines: Option<usize>, search: Option<&str>) -> Result<String, String> {
    if mode == "scrollback" {
        let all = session.scrollback().map_err(|e| format!("{e:#}"))?;
        let mut kept: Vec<&str> = all.lines().collect();
        if let Some(pattern) = search {
            let re = Regex::new(pattern).map_err(|e| format!("bad regex: {e}"))?;
            kept.retain(|l| re.is_match(l));
        }
        let n = lines.unwrap_or(200);
        let skip = kept.len().saturating_sub(n);
        let mut out = format!("[{}] {} lines", session.name, kept.len());
        if skip > 0 {
            out.push_str(&format!(", showing the last {n}"));
        }
        out.push('\n');
        for l in &kept[skip..] {
            out.push_str(l);
            out.push('\n');
        }
        return Ok(out);
    }
    let snapshot = session.snapshot().map_err(|e| format!("{e:#}"))?;
    let foreground = session.foreground();
    let exit = session.exit();
    let st = Status {
        name: &session.name,
        foreground: foreground.as_ref(),
        exit: exit.as_deref(),
        reason: foreground.as_ref().map(|f| f.activity.as_str()),
    };
    let mut last = session.last_lines.lock().unwrap();
    let out = if mode == "diff" { view::diff(last.as_deref(), &snapshot, &st) } else { view::full(&snapshot, &st) };
    *last = Some(snapshot.lines.clone());
    Ok(out)
}

/// Draw the screen to `path`, or the next `screen-NNN.png` in the session's
/// directory. The screen shown becomes the baseline of the next diff.
/// Returns where it went and a caption.
pub fn screenshot(session: &Session, path: Option<&Path>) -> Result<(PathBuf, String), String> {
    let snap = session.snapshot().map_err(|e| format!("{e:#}"))?;
    let path = match path {
        Some(p) => p.to_path_buf(),
        None => {
            let mut n = session.screenshots.lock().unwrap();
            *n += 1;
            session.dir.join(format!("screen-{:03}.png", *n))
        }
    };
    render::png(&snap, &path).map_err(|e| format!("could not render: {e:#}"))?;
    *session.last_lines.lock().unwrap() = Some(snap.lines.clone());
    let caption = format!("[{}] {}x{} screenshot saved to {}", session.name, snap.cols, snap.rows, path.display());
    Ok((path, caption))
}

/// How a session stands, for a list: its exit, else its foreground program.
pub fn state(session: &Session) -> String {
    match session.exit() {
        Some(e) => e,
        None => match session.foreground() {
            Some(f) => format!("fg {} {}", f.comm, f.activity.as_str()),
            None => "running".into(),
        },
    }
}
