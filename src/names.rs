//! Is a new name allowed, and does it collide with another? Pure: names in, verdicts out.
//! Windows compares names case-insensitively (NTFS's upcase table), so collisions do too.

use std::collections::HashMap;

/// Longest name: 255 UTF-16 units. Longest path: 32 767 units, `\\?\` and the terminator included.
pub const MAX_NAME: usize = 255;
pub const MAX_PATH: usize = 32_767 - 4 - 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    Empty,
    Forbidden(char),
    Control,
    TrailingDot,
    TrailingSpace,
    Reserved(String),
    TooLong(usize),
    PathTooLong(usize),
}

impl Problem {
    /// What the row's tooltip says.
    pub fn hint(&self) -> String {
        match self {
            Problem::Empty => "The new name is empty".into(),
            Problem::Forbidden(c) => format!("Windows does not allow {c} in a name (none of < > : \" / \\ | ? *)"),
            Problem::Control => "The new name contains a control character".into(),
            Problem::TrailingDot => "A name cannot end with a dot".into(),
            Problem::TrailingSpace => "A name cannot end with a space".into(),
            Problem::Reserved(r) => format!("{r} is a device name Windows reserves, with or without an extension"),
            Problem::TooLong(n) => format!("The new name is {n} characters long; Windows allows 255"),
            Problem::PathTooLong(n) => format!("The full path would be {n} characters long; Windows allows 32 762"),
        }
    }
}

/// Device names: `CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`, `LPT0`-`LPT9` (and the superscript
/// ¹ ² ³ forms), `CONIN$`, `CONOUT$`. Windows matches them before the first dot, with trailing
/// spaces ignored: `nul.txt` and `CON .log` are taken too.
pub fn reserved(name: &str) -> Option<String> {
    let base = name.split('.').next().unwrap_or("").trim_end_matches(' ');
    let up = base.to_ascii_uppercase();
    let hit = match up.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        _ => {
            let mut c = up.chars();
            let head: String = c.by_ref().take(3).collect();
            let tail: Vec<char> = c.collect();
            (head == "COM" || head == "LPT") && tail.len() == 1 && (tail[0].is_ascii_digit() || matches!(tail[0], '¹' | '²' | '³'))
        }
    };
    hit.then(|| base.to_string())
}

/// What is wrong with `name` as a file or folder name, if anything.
pub fn name_problem(name: &str) -> Option<Problem> {
    if name.is_empty() {
        return Some(Problem::Empty);
    }
    if let Some(c) = name.chars().find(|&c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')) {
        return Some(Problem::Forbidden(c));
    }
    if name.chars().any(|c| (c as u32) < 32) {
        return Some(Problem::Control);
    }
    if name.ends_with('.') {
        return Some(Problem::TrailingDot);
    }
    if name.ends_with(' ') {
        return Some(Problem::TrailingSpace);
    }
    if let Some(r) = reserved(name) {
        return Some(Problem::Reserved(r));
    }
    let n = name.encode_utf16().count();
    if n > MAX_NAME {
        return Some(Problem::TooLong(n));
    }
    None
}

/// A full path of `units` UTF-16 units.
pub fn path_problem(units: usize) -> Option<Problem> {
    (units > MAX_PATH).then_some(Problem::PathTooLong(units))
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlUpcaseUnicodeChar(c: u16) -> u16;
}

/// The case-blind key two names collide on: each UTF-16 unit through Windows' own upcase table
/// (RtlUpcaseUnicodeChar, which NTFS's matches; locale-free). Rust's Unicode upper case is not
/// that table: it folds ς/Σ, ı/I, µ/Μ that NTFS keeps apart and misses ᾀ/ᾈ that NTFS joins.
/// One unit to one, so `ß` stays `ß`; surrogates map to themselves, so pairs survive.
pub fn fold(s: &str) -> String {
    // ASCII already uses the same mapping below. Skip the UTF-16 buffer and round trip.
    if s.is_ascii() {
        return s.to_ascii_uppercase();
    }
    let up: Vec<u16> = s.encode_utf16().map(|u| if u < 0x80 { (u as u8).to_ascii_uppercase() as u16 } else { unsafe { RtlUpcaseUnicodeChar(u) } }).collect();
    String::from_utf16_lossy(&up)
}

/// Text from outside (names, paths, errors carrying them) as the window shows it: without the
/// characters that change how text reads unseen (`invisible`: `invoice\u{202E}fdp.exe` reads
/// "invoiceexe.pdf"). For display only: paths handed to Windows, what is copied as a path and
/// what the journal holds stay raw.
pub fn shown(s: &str) -> String {
    s.chars().filter(|&c| !invisible(c)).collect()
}

/// Characters that change how the text around them reads without showing themselves: controls,
/// bidirectional embeddings, overrides, isolates and marks, zero-width spaces and line
/// separators, the soft hyphen and the Unicode tag characters (U+E0000..U+E007F). The joiners
/// U+200C (ZWNJ) and U+200D (ZWJ) are not among them: emoji sequences and Persian, Arabic and
/// Indic names need them (family rule, 2026-10-20). The template's set
/// (VibeTemplate `text.rs`).
fn invisible(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}' | '\u{200E}' | '\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}' | '\u{E0000}'..='\u{E007F}')
}

/// One entry of a folder: its name now and, when it is being renamed, its new one.
#[derive(Clone, Copy, Debug)]
pub struct Slot<'a> {
    pub current: &'a str,
    pub new: Option<&'a str>,
}

/// For each renamed slot of one folder, the first other slot that would end up with the same
/// name (case-blind), or None. Every entry ends with one name: its new one, or the one it keeps.
/// Slots that keep their name are never blamed: the renamed one is what has to change.
pub fn clashes(slots: &[Slot]) -> Vec<Option<usize>> {
    // A name that stays put wins even if it comes after every rename in the folder.
    let mut first = HashMap::with_capacity(slots.len());
    for (i, s) in slots.iter().enumerate() {
        if s.new.is_none() {
            first.entry(fold(s.current)).or_insert(i);
        }
    }
    let mut out = vec![None; slots.len()];
    for (i, s) in slots.iter().enumerate() {
        let Some(new) = s.new else { continue };
        let j = *first.entry(fold(new)).or_insert(i);
        if j != i {
            out[i] = Some(j);
            // Only the first rename needs a later match. All others point to the first.
            if slots[j].new.is_some() && out[j].is_none() {
                out[j] = Some(i);
            }
        }
    }
    out
}
