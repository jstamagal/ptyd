//! Drawing a snapshot to PNG: the emulator's cells, colours, attributes and
//! cursor, with a real monospace font. Glyphs the main font lacks come from
//! whatever font fontconfig picks for that character.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, anyhow};
use fontdue::{Font, FontSettings};

use crate::screen::{Rgb, Snapshot, is_tail};

const FONT_PX: f32 = 16.0;
const PAD: usize = 6;

struct Fonts {
    regular: Font,
    bold: Font,
    /// Fallback fonts by file path, loaded on first use.
    fallback: Mutex<HashMap<String, Option<Font>>>,
    /// Which fallback file serves a character (None: nothing has it).
    by_char: Mutex<HashMap<char, Option<String>>>,
    cell_w: usize,
    cell_h: usize,
    ascent: f32,
}

fn fc_match(pattern: &str) -> Option<String> {
    let out = Command::new("fc-match").args(["-f", "%{file}", pattern]).output().ok()?;
    let path = String::from_utf8(out.stdout).ok()?;
    (!path.is_empty() && Path::new(&path).exists()).then_some(path)
}

fn load(path: &str) -> Option<Font> {
    let data = std::fs::read(path).ok()?;
    Font::from_bytes(data, FontSettings::default()).ok()
}

fn fonts() -> Result<&'static Fonts> {
    static FONTS: OnceLock<Result<Fonts, String>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let regular_path = std::env::var("PTYD_FONT")
                .ok()
                .or_else(|| fc_match("monospace"))
                .ok_or("no monospace font found (fc-match monospace)")?;
            let regular = load(&regular_path).ok_or_else(|| format!("cannot load font {regular_path}"))?;
            let bold = fc_match("monospace:bold").and_then(|p| load(&p)).unwrap_or_else(|| regular.clone());
            let metrics = regular.metrics('M', FONT_PX);
            let line = regular.horizontal_line_metrics(FONT_PX).ok_or("font has no horizontal metrics")?;
            Ok(Fonts {
                cell_w: metrics.advance_width.ceil() as usize,
                cell_h: line.new_line_size.ceil() as usize,
                ascent: line.ascent,
                regular,
                bold,
                fallback: Mutex::new(HashMap::new()),
                by_char: Mutex::new(HashMap::new()),
            })
        })
        .as_ref()
        .map_err(|e| anyhow!("{e}"))
}

impl Fonts {
    /// Coverage bitmap for `c`, with its metrics.
    fn raster(&self, c: char, bold: bool) -> Option<(fontdue::Metrics, Vec<u8>)> {
        let primary = if bold { &self.bold } else { &self.regular };
        if primary.lookup_glyph_index(c) != 0 {
            return Some(primary.rasterize(c, FONT_PX));
        }
        let path = {
            let mut by_char = self.by_char.lock().unwrap();
            by_char
                .entry(c)
                .or_insert_with(|| fc_match(&format!(":charset={:x}", c as u32)))
                .clone()?
        };
        let mut fallback = self.fallback.lock().unwrap();
        let font = fallback.entry(path.clone()).or_insert_with(|| load(&path));
        let font = font.as_ref()?;
        (font.lookup_glyph_index(c) != 0).then(|| font.rasterize(c, FONT_PX))
    }
}

fn blend(dst: &mut [u8], fg: Rgb, alpha: u8) {
    let a = alpha as u32;
    for (i, ch) in [fg.0, fg.1, fg.2].into_iter().enumerate() {
        dst[i] = ((ch as u32 * a + dst[i] as u32 * (255 - a)) / 255) as u8;
    }
}

fn dim(c: Rgb) -> Rgb {
    (c.0 / 2 + 20, c.1 / 2 + 20, c.2 / 2 + 20)
}

pub fn png(snap: &Snapshot, path: &Path) -> Result<()> {
    let f = fonts()?;
    let cols = snap.cols as usize;
    let rows = snap.rows as usize;
    let width = cols * f.cell_w + 2 * PAD;
    let height = rows * f.cell_h + 2 * PAD;
    let mut img = vec![0u8; width * height * 3];
    for px in img.as_chunks_mut::<3>().0 {
        px.copy_from_slice(&[snap.default_bg.0, snap.default_bg.1, snap.default_bg.2]);
    }
    let fill = |img: &mut Vec<u8>, x0: usize, y0: usize, w: usize, h: usize, c: Rgb| {
        for y in y0..(y0 + h).min(height) {
            for x in x0..(x0 + w).min(width) {
                let i = (y * width + x) * 3;
                img[i..i + 3].copy_from_slice(&[c.0, c.1, c.2]);
            }
        }
    };

    for (r, row) in snap.cells.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            if is_tail(row, c) {
                continue;
            }
            let span = if cell.wide { 2 } else { 1 };
            let x0 = PAD + c * f.cell_w;
            let y0 = PAD + r * f.cell_h;
            if cell.bg != snap.default_bg {
                fill(&mut img, x0, y0, f.cell_w * span, f.cell_h, cell.bg);
            }
            let fg = if cell.faint { dim(cell.fg) } else { cell.fg };
            for ch in cell.text.chars().filter(|ch| *ch != ' ') {
                let Some((m, bitmap)) = f.raster(ch, cell.bold) else {
                    // Nothing has this glyph: draw an outlined box.
                    let (w, h) = (f.cell_w * span - 2, f.cell_h - 4);
                    for dx in 0..w {
                        fill(&mut img, x0 + 1 + dx, y0 + 2, 1, 1, fg);
                        fill(&mut img, x0 + 1 + dx, y0 + 1 + h, 1, 1, fg);
                    }
                    for dy in 0..h {
                        fill(&mut img, x0 + 1, y0 + 2 + dy, 1, 1, fg);
                        fill(&mut img, x0 + w, y0 + 2 + dy, 1, 1, fg);
                    }
                    break;
                };
                let gx = x0 as i64 + m.xmin as i64;
                let gy = y0 as i64 + (f.ascent as i64) - m.height as i64 - m.ymin as i64;
                for by in 0..m.height {
                    for bx in 0..m.width {
                        let alpha = bitmap[by * m.width + bx];
                        if alpha == 0 {
                            continue;
                        }
                        let (x, y) = (gx + bx as i64, gy + by as i64);
                        if x < 0 || y < 0 || x as usize >= width || y as usize >= height {
                            continue;
                        }
                        let i = (y as usize * width + x as usize) * 3;
                        blend(&mut img[i..i + 3], fg, alpha);
                    }
                }
            }
            if cell.underline {
                fill(&mut img, x0, y0 + f.ascent as usize + 2, f.cell_w * span, 1, fg);
            }
            if cell.strike {
                fill(&mut img, x0, y0 + f.cell_h / 2, f.cell_w * span, 1, fg);
            }
        }
    }

    if let (Some((r, c)), true) = (snap.cursor, snap.cursor_visible) {
        let (r, c) = (r as usize, c as usize);
        if r < rows && c < cols {
            let x0 = PAD + c * f.cell_w;
            let y0 = PAD + r * f.cell_h;
            let colour = (0xff, 0xcc, 0x00);
            fill(&mut img, x0, y0, f.cell_w, 2, colour);
            fill(&mut img, x0, y0 + f.cell_h - 2, f.cell_w, 2, colour);
            fill(&mut img, x0, y0, 2, f.cell_h, colour);
            fill(&mut img, x0 + f.cell_w - 2, y0, 2, f.cell_h, colour);
        }
    }

    let file = std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&img)?;
    Ok(())
}
