//! Waiting until a session reaches a state, without guessed sleeps.
//!
//! Quiet is counted from the later of the last output and the start of the
//! wait, so a wait after input never ends before the program has had the
//! quiet window to answer.
//!
//! "Settled" means all of: no output for the quiet window, no synchronized-
//! output frame open, every thread in the foreground group asleep in an input
//! wait, and the group's CPU time unchanged across two samples. The quiet
//! window grows when output has been arriving in a steady rhythm (spinners,
//! clocks), so an animation does not count as idle between frames.

use std::time::{Duration, Instant};

use anyhow::Result;
use regex::Regex;

use crate::procstate::{Activity, Foreground};
use crate::screen::Snapshot;
use crate::session::Session;

const TICK: Duration = Duration::from_millis(20);
const BASE_QUIET: Duration = Duration::from_millis(60);
const MAX_QUIET: Duration = Duration::from_millis(800);

#[derive(Clone, Debug)]
pub enum Until {
    Settle,
    Text { needle: String, gone: bool },
    Regex { re: Regex, gone: bool },
    Exit,
    Foreground(String),
    Quiet(Duration),
}

impl Until {
    pub fn describe(&self) -> String {
        match self {
            Until::Settle => "settle".into(),
            Until::Text { needle, gone: false } => format!("text {needle:?} on screen"),
            Until::Text { needle, gone: true } => format!("text {needle:?} gone"),
            Until::Regex { re, gone: false } => format!("regex /{re}/ on screen"),
            Until::Regex { re, gone: true } => format!("regex /{re}/ gone"),
            Until::Exit => "exit".into(),
            Until::Foreground(name) => format!("foreground {name}"),
            Until::Quiet(d) => format!("quiet {}ms", d.as_millis()),
        }
    }
}

pub struct Outcome {
    pub met: bool,
    /// Why the wait ended, for the status line.
    pub reason: String,
    pub elapsed: Duration,
    pub foreground: Option<Foreground>,
    pub snapshot: Snapshot,
}

/// How long output must stay quiet before the screen counts as a finished
/// frame, given the recent output rhythm.
fn required_quiet(bursts: &[Instant], now: Instant) -> Duration {
    let recent: Vec<Instant> =
        bursts.iter().copied().filter(|b| now.duration_since(*b) < Duration::from_secs(2)).collect();
    if recent.len() < 4 {
        return BASE_QUIET;
    }
    let mut gaps: Vec<Duration> = recent.windows(2).map(|w| w[1].duration_since(w[0])).collect();
    gaps.sort_unstable();
    let median = gaps[gaps.len() / 2];
    (median * 3 / 2).clamp(BASE_QUIET, MAX_QUIET)
}

fn describe_fg(fg: &Option<Foreground>) -> String {
    match fg {
        Some(f) if f.wchan.is_empty() => format!("{} {}", f.comm, f.activity.as_str()),
        Some(f) => format!("{} {} ({})", f.comm, f.activity.as_str(), f.wchan),
        None => "no foreground process".into(),
    }
}

fn screen_matches(snap: &Snapshot, until: &Until) -> bool {
    let text = snap.text();
    match until {
        Until::Text { needle, gone } => text.contains(needle.as_str()) != *gone,
        Until::Regex { re, gone } => re.is_match(&text) != *gone,
        _ => false,
    }
}

pub fn wait(session: &Session, until: &Until, timeout: Duration) -> Result<Outcome> {
    let start = Instant::now();
    let mut last_cpu: Option<u64> = None;
    let mut idle_samples = 0u32;
    let mut seen_bytes: Option<u64> = None;
    let mut matched_at: Option<Instant> = None;

    loop {
        let now = Instant::now();
        let elapsed = now.duration_since(start);
        let (quiet, need, sync, exit, bytes) = {
            let live = session.live.lock().unwrap();
            let bursts: Vec<Instant> = live.bursts.iter().copied().collect();
            // Output from before the wait is not this wait's quiet: right
            // after input, the program has not answered yet.
            (
                now.duration_since(live.last_output.max(start)),
                required_quiet(&bursts, now),
                live.sync_output,
                live.exit.clone(),
                live.bytes_out,
            )
        };
        let frame_done = quiet >= need && !sync;

        let finish = |met: bool, reason: String| -> Result<Outcome> {
            let foreground = session.foreground();
            let snapshot = session.snapshot()?;
            Ok(Outcome { met, reason, elapsed: start.elapsed(), foreground, snapshot })
        };

        match until {
            Until::Settle => {
                if let Some(exit) = &exit {
                    if quiet >= BASE_QUIET {
                        return finish(true, exit.clone());
                    }
                } else if frame_done {
                    let fg = session.foreground();
                    match &fg {
                        Some(f) if f.activity == Activity::Input => {
                            if last_cpu == Some(f.cpu_ticks) {
                                idle_samples += 1;
                            } else {
                                idle_samples = 0;
                            }
                            last_cpu = Some(f.cpu_ticks);
                            if idle_samples >= 1 {
                                return finish(true, describe_fg(&fg));
                            }
                        }
                        _ => {
                            idle_samples = 0;
                            last_cpu = fg.as_ref().map(|f| f.cpu_ticks);
                        }
                    }
                }
            }
            Until::Text { .. } | Until::Regex { .. } => {
                if seen_bytes != Some(bytes) || matched_at.is_some() {
                    seen_bytes = Some(bytes);
                    let snap = session.snapshot()?;
                    if screen_matches(&snap, until) {
                        matched_at.get_or_insert(now);
                    } else {
                        matched_at = None;
                    }
                }
                // Return once the frame that matched has finished drawing.
                if let Some(at) = matched_at
                    && (frame_done || now.duration_since(at) > Duration::from_millis(300)) {
                        return finish(true, format!("{} after {:.1}s", until.describe(), elapsed.as_secs_f64()));
                    }
                if let Some(exit) = &exit
                    && quiet >= BASE_QUIET && matched_at.is_none() {
                        return finish(false, format!("{exit} before {}", until.describe()));
                    }
            }
            Until::Exit => {
                if let Some(exit) = &exit
                    && quiet >= BASE_QUIET {
                        return finish(true, exit.clone());
                    }
            }
            Until::Foreground(name) => {
                if let Some(exit) = &exit
                    && quiet >= BASE_QUIET
                {
                    return finish(false, format!("{exit} before foreground {name}"));
                }
                if frame_done {
                    let fg = session.foreground();
                    if fg.as_ref().is_some_and(|f| f.comm == *name) {
                        return finish(true, describe_fg(&fg));
                    }
                }
            }
            Until::Quiet(d) => {
                if quiet >= *d && !sync {
                    return finish(true, format!("quiet for {}ms", quiet.as_millis()));
                }
            }
        }

        if elapsed >= timeout {
            let fg = session.foreground();
            let what = match until {
                Until::Settle if !frame_done => {
                    if need > BASE_QUIET {
                        format!("still drawing (output every ~{}ms)", need.as_millis() * 2 / 3)
                    } else {
                        "still printing".into()
                    }
                }
                _ => describe_fg(&fg),
            };
            return finish(
                false,
                format!("timed out after {:.1}s waiting for {}: {what}", elapsed.as_secs_f64(), until.describe()),
            );
        }
        std::thread::sleep(TICK);
    }
}
