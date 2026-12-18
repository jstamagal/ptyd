//! Parsing key chords like `ctrl-r`, `alt-enter`, `shift-tab`, `C-x`, `f5`.
//!
//! A chord is turned into a Ghostty key event; the encoder then produces the
//! bytes for whatever keyboard mode the program has switched on (application
//! cursor keys, modifyOtherKeys, kitty flags).

use libghostty_vt::key::{Key, Mods};

#[derive(Clone, Debug)]
pub struct Chord {
    pub mods: Mods,
    pub key: Key,
    /// Text the key produces before Ctrl/Alt are applied.
    pub text: Option<String>,
    pub unshifted: Option<char>,
    /// The chord as written, for error messages and the action log.
    pub spec: String,
}

impl Chord {
    pub fn is_plain_escape(&self) -> bool {
        self.key == Key::Escape && self.mods.is_empty()
    }
}

fn key_at(base: Key, offset: u32) -> Key {
    Key::try_from(base as u32 + offset).unwrap_or(Key::Unidentified)
}

fn named(name: &str) -> Option<Key> {
    Some(match name {
        "enter" | "return" | "ret" | "cr" => Key::Enter,
        "tab" => Key::Tab,
        "esc" | "escape" => Key::Escape,
        "backspace" | "bs" | "bksp" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "insert" | "ins" => Key::Insert,
        "home" => Key::Home,
        "end" => Key::End,
        "pgup" | "pageup" | "page_up" => Key::PageUp,
        "pgdn" | "pgdown" | "pagedown" | "page_down" => Key::PageDown,
        "up" => Key::ArrowUp,
        "down" => Key::ArrowDown,
        "left" => Key::ArrowLeft,
        "right" => Key::ArrowRight,
        "space" | "spc" => Key::Space,
        _ => {
            let n: u32 = name.strip_prefix('f')?.parse().ok()?;
            if (1..=24).contains(&n) {
                return Some(key_at(Key::F1, n - 1));
            }
            return None;
        }
    })
}

/// The physical key and unshifted character for one character on a US
/// layout, and whether it needs shift.
fn char_key(c: char) -> (Key, Option<char>, bool) {
    if c.is_ascii_lowercase() {
        return (key_at(Key::A, c as u32 - 'a' as u32), Some(c), false);
    }
    if c.is_ascii_uppercase() {
        let lower = c.to_ascii_lowercase();
        return (key_at(Key::A, lower as u32 - 'a' as u32), Some(lower), true);
    }
    if c.is_ascii_digit() {
        return (key_at(Key::Digit0, c as u32 - '0' as u32), Some(c), false);
    }
    let (key, base, shift) = match c {
        '`' => (Key::Backquote, '`', false),
        '~' => (Key::Backquote, '`', true),
        '\\' => (Key::Backslash, '\\', false),
        '|' => (Key::Backslash, '\\', true),
        '[' => (Key::BracketLeft, '[', false),
        '{' => (Key::BracketLeft, '[', true),
        ']' => (Key::BracketRight, ']', false),
        '}' => (Key::BracketRight, ']', true),
        ',' => (Key::Comma, ',', false),
        '<' => (Key::Comma, ',', true),
        '.' => (Key::Period, '.', false),
        '>' => (Key::Period, '.', true),
        '=' => (Key::Equal, '=', false),
        '+' => (Key::Equal, '=', true),
        '-' => (Key::Minus, '-', false),
        '_' => (Key::Minus, '-', true),
        '\'' => (Key::Quote, '\'', false),
        '"' => (Key::Quote, '\'', true),
        ';' => (Key::Semicolon, ';', false),
        ':' => (Key::Semicolon, ';', true),
        '/' => (Key::Slash, '/', false),
        '?' => (Key::Slash, '/', true),
        ' ' => (Key::Space, ' ', false),
        '!' => (Key::Digit1, '1', true),
        '@' => (Key::Digit2, '2', true),
        '#' => (Key::Digit3, '3', true),
        '$' => (Key::Digit4, '4', true),
        '%' => (Key::Digit5, '5', true),
        '^' => (Key::Digit6, '6', true),
        '&' => (Key::Digit7, '7', true),
        '*' => (Key::Digit8, '8', true),
        '(' => (Key::Digit9, '9', true),
        ')' => (Key::Digit0, '0', true),
        _ => return (Key::Unidentified, None, false),
    };
    (key, Some(base), shift)
}

fn modifier(token: &str) -> Option<Mods> {
    Some(match token {
        "ctrl" | "control" | "c" | "ctl" => Mods::CTRL,
        "alt" | "meta" | "m" | "opt" | "option" => Mods::ALT,
        "shift" | "s" => Mods::SHIFT,
        "super" | "cmd" | "win" => Mods::SUPER,
        _ => return None,
    })
}

/// Parse one chord. Modifiers are joined with `-` or `+`; the last part is
/// the key: a name (`enter`, `pgdn`, `f5`) or a single character.
pub fn parse(spec: &str) -> Result<Chord, String> {
    if spec.is_empty() {
        return Err("empty key".into());
    }
    let sep = if spec.len() > 1 && spec[..spec.len() - 1].contains('+') { '+' } else { '-' };
    let mut parts: Vec<&str> = spec.split(sep).collect();
    // `ctrl--` and `alt++` name the separator key itself.
    if parts.len() >= 2 && parts.last() == Some(&"") && parts[parts.len() - 2].is_empty() {
        parts.truncate(parts.len() - 2);
        parts.push(if sep == '+' { "+" } else { "-" });
    }
    let (last, mod_parts) = parts.split_last().ok_or("empty key")?;
    let mut mods = Mods::empty();
    for part in mod_parts {
        mods |= modifier(&part.to_ascii_lowercase())
            .ok_or_else(|| format!("unknown modifier {part:?} in key {spec:?}"))?;
    }

    let lower = last.to_ascii_lowercase();
    if last.chars().count() > 1 {
        let key = named(&lower).ok_or_else(|| {
            format!(
                "unknown key {last:?} in {spec:?}; use a name (enter, tab, esc, backspace, delete, \
                 insert, home, end, pgup, pgdn, up, down, left, right, space, f1-f24) or one \
                 character, and send words with `text`"
            )
        })?;
        let text = (key == Key::Space).then(|| " ".to_string());
        let unshifted = (key == Key::Space).then_some(' ');
        return Ok(Chord { mods, key, text, unshifted, spec: spec.to_string() });
    }

    let mut c = last.chars().next().ok_or("empty key")?;
    // Ctrl has no capitals: `ctrl-R` is the Ctrl-R a terminal sends for
    // either case, and Shift is only there when written (`ctrl-shift-r`).
    if mods.contains(Mods::CTRL) && c.is_ascii_uppercase() {
        c = c.to_ascii_lowercase();
    }
    let (key, unshifted, needs_shift) = char_key(c);
    if needs_shift {
        mods |= Mods::SHIFT;
    }
    Ok(Chord { mods, key, text: Some(c.to_string()), unshifted, spec: spec.to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords() {
        let c = parse("ctrl-r").unwrap();
        assert_eq!((c.key, c.mods), (Key::R, Mods::CTRL));
        let c = parse("C-x").unwrap();
        assert_eq!((c.key, c.mods), (Key::X, Mods::CTRL));
        let c = parse("shift-tab").unwrap();
        assert_eq!((c.key, c.mods), (Key::Tab, Mods::SHIFT));
        let c = parse("alt+enter").unwrap();
        assert_eq!((c.key, c.mods), (Key::Enter, Mods::ALT));
        let c = parse("ctrl--").unwrap();
        assert_eq!((c.key, c.mods), (Key::Minus, Mods::CTRL));
        let c = parse("f12").unwrap();
        assert_eq!(c.key, Key::F12);
        let c = parse("ctrl-R").unwrap();
        assert_eq!((c.key, c.mods), (Key::R, Mods::CTRL));
        let c = parse("ctrl-shift-r").unwrap();
        assert_eq!((c.key, c.mods), (Key::R, Mods::CTRL | Mods::SHIFT));
        let c = parse("alt-X").unwrap();
        assert_eq!((c.key, c.mods), (Key::X, Mods::ALT | Mods::SHIFT));
        let c = parse("?").unwrap();
        assert_eq!((c.key, c.mods), (Key::Slash, Mods::SHIFT));
        assert!(parse("ctrl-banana").is_err());
    }
}
