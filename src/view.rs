//! Turning a snapshot into the text a model reads.
//!
//! Rows are numbered from 1 so a model can point at them. Plain text loses
//! how TUIs mark things, so two lists follow the rows: highlights (text whose
//! background stands out from its surroundings: the selected item, the
//! focused button) and styles (coloured or bold text, grouped by style).

use std::collections::HashMap;
use std::fmt::Write;

use crate::procstate::Foreground;
use crate::screen::{Rgb, Snapshot, is_tail};

const MAX_HIGHLIGHTS: usize = 30;

pub struct Status<'a> {
    pub name: &'a str,
    pub foreground: Option<&'a Foreground>,
    pub exit: Option<&'a str>,
    pub reason: Option<&'a str>,
}

pub fn status(snap: &Snapshot, st: &Status) -> String {
    let mut s = format!("[{}]", st.name);
    match (st.exit, st.foreground) {
        (Some(exit), _) => write!(s, " {exit}").unwrap(),
        (None, Some(fg)) => write!(s, " fg {} (pid {})", fg.comm, fg.pid).unwrap(),
        (None, None) => {}
    }
    write!(s, " · {}x{}", snap.cols, snap.rows).unwrap();
    match snap.cursor {
        Some((r, c)) if snap.cursor_visible => write!(s, " · cursor {},{}", r + 1, c + 1).unwrap(),
        Some((r, c)) => write!(s, " · cursor hidden at {},{}", r + 1, c + 1).unwrap(),
        None => s.push_str(" · cursor off screen"),
    }
    if !snap.modes.is_empty() {
        write!(s, " · {}", snap.modes.join(" ")).unwrap();
    }
    if !snap.title.is_empty() {
        write!(s, " · title {:?}", snap.title).unwrap();
    }
    if let Some(reason) = st.reason.filter(|r| Some(*r) != st.exit) {
        write!(s, " · {reason}").unwrap();
    }
    s
}

fn number_width(rows: usize) -> usize {
    rows.to_string().len()
}

fn push_rows(out: &mut String, snap: &Snapshot, rows: impl Iterator<Item = usize>, collapse_blank: bool) {
    let width = number_width(snap.lines.len());
    let rows: Vec<usize> = rows.collect();
    let mut i = 0;
    while i < rows.len() {
        let r = rows[i];
        let line = &snap.lines[r];
        if collapse_blank && line.is_empty() {
            let mut j = i;
            while j + 1 < rows.len() && rows[j + 1] == rows[j] + 1 && snap.lines[rows[j + 1]].is_empty() {
                j += 1;
            }
            if j > i {
                writeln!(out, "{:>width$}│ (rows {}-{} blank)", r + 1, r + 1, rows[j] + 1).unwrap();
                i = j + 1;
                continue;
            }
        }
        writeln!(out, "{:>width$}│{}", r + 1, line).unwrap();
        i += 1;
    }
}

/// Blank, box-drawing and block characters: borders, not content.
fn is_frame(ch: char) -> bool {
    ch.is_whitespace() || ('\u{2500}'..='\u{259f}').contains(&ch) || "-|+=_".contains(ch)
}

/// Text that stands out from what surrounds it: a stretch of cells whose
/// background differs from the cells to its left and right and from the rows
/// above and below. That is the selected menu item, the focused button, the
/// highlighted line, whether drawn with reverse video or a colour.
pub fn highlights(snap: &Snapshot) -> Vec<String> {
    let rows = snap.cells.len();
    let bg_at = |r: usize, c: usize| snap.cells.get(r).and_then(|row| row.get(c)).map(|cell| cell.bg);
    // Most common background of row `r` over columns first..=last.
    let band_bg = |r: usize, first: usize, last: usize| {
        let mut counts: HashMap<Rgb, usize> = HashMap::new();
        for c in first..=last {
            if let Some(bg) = bg_at(r, c) {
                *counts.entry(bg).or_default() += 1;
            }
        }
        counts.into_iter().max_by_key(|(_, n)| *n).map(|(bg, _)| bg)
    };

    struct Segment {
        row: usize,
        first: usize,
        last: usize,
        bg: Rgb,
    }
    let mut found: Vec<Segment> = Vec::new();
    for (r, row) in snap.cells.iter().enumerate() {
        let mut c = 0;
        while c < row.len() {
            let bg = row[c].bg;
            let first = c;
            while c < row.len() && row[c].bg == bg {
                c += 1;
            }
            let last = c - 1;
            let differs = |other: Option<Rgb>| other.is_none_or(|o| o != bg);
            let left = differs(first.checked_sub(1).and_then(|lc| bg_at(r, lc)));
            let right = differs(bg_at(r, last + 1));
            let up = differs(r.checked_sub(1).and_then(|ur| band_bg(ur, first, last)));
            let down = differs((r + 1 < rows).then(|| band_bg(r + 1, first, last)).flatten());
            let sides = [left, right, up, down].iter().filter(|d| **d).count();
            let whole_row = first == 0 && last + 1 == row.len();
            let stands_out = sides >= 3 && (up || down) && !(whole_row && !(up && down));
            let has_words = row[first..=last].iter().any(|cell| cell.text.chars().any(|ch| !is_frame(ch)));
            if stands_out && has_words {
                found.push(Segment { row: r, first, last, bg });
            }
        }
    }
    // Join pieces of one highlight split by a small gap ("2" and "banana").
    let mut merged: Vec<Segment> = Vec::new();
    for seg in found {
        if let Some(prev) = merged.last_mut() {
            if prev.row == seg.row && prev.bg == seg.bg && seg.first <= prev.last + 4 {
                prev.last = seg.last;
                continue;
            }
        }
        merged.push(seg);
    }
    let total = merged.len();
    merged
        .iter()
        .take(MAX_HIGHLIGHTS)
        .map(|seg| {
            let row = &snap.cells[seg.row];
            let mut text = String::new();
            for c in seg.first..=seg.last {
                if !is_tail(row, c) {
                    text.push_str(if row[c].text.is_empty() { " " } else { &row[c].text });
                }
            }
            let style = row[seg.first..=seg.last]
                .iter()
                .find(|cell| !cell.text.trim().is_empty())
                .map(|cell| snap.style_names[cell.style as usize].as_str())
                .unwrap_or("");
            let style = if style.is_empty() { "default".to_string() } else { style.to_string() };
            format!("r{} c{}-{} {} {:?}", seg.row + 1, seg.first + 1, seg.last + 1, style, text.trim())
        })
        .chain((total > MAX_HIGHLIGHTS).then(|| format!("… {} more", total - MAX_HIGHLIGHTS)))
        .collect()
}

/// Styled text grouped by style: `fg=red "error:" "3"`. Styles covering a
/// large share of the text are the program's normal look and are left out.
pub fn styles(snap: &Snapshot) -> Vec<String> {
    let mut by_style: HashMap<u16, (usize, Vec<String>)> = HashMap::new();
    let mut text_cells = 0usize;
    for row in &snap.cells {
        let mut c = 0;
        while c < row.len() {
            let style = row[c].style;
            let mut word = String::new();
            while c < row.len() && row[c].style == style {
                if !is_tail(row, c) {
                    word.push_str(if row[c].text.is_empty() { " " } else { &row[c].text });
                }
                c += 1;
            }
            let trimmed = word.trim();
            if trimmed.is_empty() {
                continue;
            }
            text_cells += trimmed.chars().count();
            let entry = by_style.entry(style).or_default();
            entry.0 += trimmed.chars().count();
            if entry.1.len() < 4 && !entry.1.iter().any(|w| w == trimmed) {
                entry.1.push(trimmed.chars().take(40).collect());
            }
        }
    }
    let mut out: Vec<(usize, String)> = by_style
        .into_iter()
        .filter(|(style, (n, _))| *style != 0 && *n * 100 < text_cells.max(1) * 30)
        .map(|(style, (n, words))| {
            let samples: Vec<String> = words.iter().map(|w| format!("{w:?}")).collect();
            (n, format!("{} {}", snap.style_names[style as usize], samples.join(" ")))
        })
        .collect();
    out.sort_by_key(|(n, _)| *n);
    out.into_iter().take(8).map(|(_, s)| s).collect()
}

fn push_tail(out: &mut String, snap: &Snapshot) {
    let lights = highlights(snap);
    if !lights.is_empty() {
        out.push_str("highlights:\n");
        for l in lights {
            writeln!(out, "  {l}").unwrap();
        }
    }
    let styled = styles(snap);
    if !styled.is_empty() {
        writeln!(out, "styles: {}", styled.join(" · ")).unwrap();
    }
    if !snap.events.is_empty() {
        writeln!(out, "events: {}", snap.events.join("; ")).unwrap();
    }
}

pub fn full(snap: &Snapshot, st: &Status) -> String {
    let mut out = status(snap, st);
    out.push('\n');
    let last = snap.lines.iter().rposition(|l| !l.is_empty());
    match last {
        None => out.push_str("(screen is blank)\n"),
        Some(last) => {
            push_rows(&mut out, snap, 0..=last, true);
            let width = number_width(snap.lines.len());
            if last + 2 == snap.lines.len() {
                writeln!(out, "{:>width$}│ (row {} blank)", last + 2, last + 2).unwrap();
            } else if last + 2 < snap.lines.len() {
                writeln!(out, "{:>width$}│ (rows {}-{} blank)", last + 2, last + 2, snap.lines.len()).unwrap();
            }
        }
    }
    push_tail(&mut out, snap);
    out
}

/// Only the rows that changed since `prev`; the full screen when most of it
/// changed or the size differs.
pub fn diff(prev: Option<&[String]>, snap: &Snapshot, st: &Status) -> String {
    let Some(prev) = prev.filter(|p| p.len() == snap.lines.len()) else {
        return full(snap, st);
    };
    let changed: Vec<usize> = (0..snap.lines.len()).filter(|&r| prev[r] != snap.lines[r]).collect();
    if changed.len() * 2 > snap.lines.len() {
        return full(snap, st);
    }
    let mut out = status(snap, st);
    out.push('\n');
    if changed.is_empty() {
        out.push_str("(screen text unchanged)\n");
    } else {
        writeln!(out, "changed {} of {} rows:", changed.len(), snap.lines.len()).unwrap();
        push_rows(&mut out, snap, changed.into_iter(), false);
    }
    push_tail(&mut out, snap);
    out
}
