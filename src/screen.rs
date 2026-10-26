//! A point-in-time copy of the emulator screen that can leave the session
//! thread (Ghostty's handles are `!Send`).

pub type Rgb = (u8, u8, u8);

#[derive(Clone, Debug, Default)]
pub struct CellInfo {
    /// The grapheme in this cell; empty for the second half of a wide char.
    pub text: String,
    pub wide: bool,
    pub fg: Rgb,
    pub bg: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub faint: bool,
    pub underline: bool,
    pub strike: bool,
    /// Index into `Snapshot::style_names`; 0 is the default style.
    pub style: u16,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub cols: u16,
    pub rows: u16,
    /// One string per screen row, trailing blanks trimmed.
    pub lines: Vec<String>,
    pub cells: Vec<Vec<CellInfo>>,
    /// Readable names of the distinct styles on screen ("reverse",
    /// "bold fg=red"); index 0 is "" (default).
    pub style_names: Vec<String>,
    /// Zero-based (row, col) of the cursor when it is on screen.
    pub cursor: Option<(u16, u16)>,
    pub cursor_visible: bool,
    pub title: String,
    pub pwd: String,
    /// Modes worth knowing about: alt-screen, app-cursor, mouse, paste, ...
    pub modes: Vec<&'static str>,
    /// Bell, title and clipboard events since the previous snapshot.
    pub events: Vec<String>,
    pub default_fg: Rgb,
    pub default_bg: Rgb,
}

impl Snapshot {
    /// Find `needle` on screen; returns zero-based (row, first col, last col)
    /// in cells for every match.
    pub fn find(&self, needle: &str) -> Vec<(u16, u16, u16)> {
        let mut found = Vec::new();
        if needle.is_empty() {
            return found;
        }
        for (r, row) in self.cells.iter().enumerate() {
            // Map byte offsets of the row text to cell columns.
            let mut text = String::new();
            let mut col_of_byte = Vec::new();
            for (c, cell) in row.iter().enumerate() {
                let piece = if cell.text.is_empty() && !is_tail(row, c) { " " } else { &cell.text };
                for _ in 0..piece.len() {
                    col_of_byte.push(c as u16);
                }
                text.push_str(piece);
            }
            for (start, m) in text.match_indices(needle) {
                let first = col_of_byte[start];
                let last = col_of_byte[start + m.len() - 1];
                found.push((r as u16, first, last));
            }
        }
        found
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
}

/// True when cell `c` is the right half of a wide character.
pub fn is_tail(row: &[CellInfo], c: usize) -> bool {
    c > 0 && row[c - 1].wide && row[c].text.is_empty()
}
