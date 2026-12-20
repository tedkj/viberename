//! The steps (rules) of a rename, as pure functions of a name and the item's facts.
//!
//! A name is split into a stem and an extension: the extension is everything after the last
//! dot, a leading dot is not an extension (`.gitignore` has none) and `.tar.gz` counts as `.gz`.
//! Folders have no extension: their whole name is the stem. Every step has a scope (the stem,
//! the extension or the whole name) and is applied in order; a step whose settings do not make
//! sense (a broken regular expression, an unknown template field) does nothing and says why.

use serde::{Deserialize, Serialize};

// ---------- names ----------

/// A name as the steps see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    pub stem: String,
    /// None: no dot at all (or a folder). Some(""): the name ends in a dot.
    pub ext: Option<String>,
}

impl Name {
    pub fn split(name: &str, is_dir: bool) -> Name {
        if is_dir {
            return Name { stem: name.to_string(), ext: None };
        }
        match name.rfind('.') {
            Some(i) if i > 0 => Name { stem: name[..i].to_string(), ext: Some(name[i + 1..].to_string()) },
            _ => Name { stem: name.to_string(), ext: None },
        }
    }

    pub fn full(&self) -> String {
        match &self.ext {
            Some(e) => format!("{}.{}", self.stem, e),
            None => self.stem.clone(),
        }
    }
}

// ---------- dates ----------

/// A wall-clock time (local, as Explorer shows it; EXIF dates are local already).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct Stamp {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl Stamp {
    /// `YYYY` `YY` `MM` `DD` `hh` `mm` `ss`; everything else is kept as typed.
    pub fn format(&self, pattern: &str) -> String {
        let mut out = String::new();
        let mut rest = pattern;
        while !rest.is_empty() {
            let (tok, val): (&str, String) = if rest.starts_with("YYYY") {
                ("YYYY", format!("{:04}", self.year))
            } else if rest.starts_with("YY") {
                ("YY", format!("{:02}", self.year % 100))
            } else if rest.starts_with("MM") {
                ("MM", format!("{:02}", self.month))
            } else if rest.starts_with("DD") {
                ("DD", format!("{:02}", self.day))
            } else if rest.starts_with("hh") {
                ("hh", format!("{:02}", self.hour))
            } else if rest.starts_with("mm") {
                ("mm", format!("{:02}", self.minute))
            } else if rest.starts_with("ss") {
                ("ss", format!("{:02}", self.second))
            } else {
                let c = rest.chars().next().unwrap();
                out.push(c);
                rest = &rest[c.len_utf8()..];
                continue;
            };
            out.push_str(&val);
            rest = &rest[tok.len()..];
        }
        out
    }
}

// ---------- facts ----------

/// What a step may know about an item besides its name. Dates are read lazily: a date taken
/// costs a file read, so it is only asked for when a step needs it.
pub trait Facts {
    fn is_dir(&self) -> bool;
    fn size(&self) -> u64;
    fn modified(&self) -> Option<Stamp>;
    fn created(&self) -> Option<Stamp>;
    /// EXIF DateTimeOriginal, None when the file has none (or is online-only).
    fn taken(&self) -> Option<Stamp>;
    /// The name of the folder the item is in.
    fn parent(&self) -> String;
    /// An online-only cloud file: never opened, so `taken` is None without a look.
    fn online_only(&self) -> bool {
        false
    }
}

/// Where the item stands in the list: the counters count only included items, in list order.
#[derive(Clone, Copy, Debug, Default)]
pub struct Counter {
    /// 0-based among all included items.
    pub index: u64,
    /// 0-based among the included items of its folder.
    pub in_folder: u64,
}

/// What applying the steps noticed along the way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Notes {
    /// A date taken was asked for and the file has none: the modified date stood in.
    pub taken_fallback: bool,
    /// A date taken was asked for and the file is online-only, so it was not opened: the
    /// modified date stood in.
    pub taken_online: bool,
}

// ---------- the steps ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    #[default]
    Name,
    Ext,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum At {
    #[default]
    Start,
    End,
    Position,
}

/// Where a number or a date goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    Start,
    #[default]
    End,
    Replace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RemoveMode {
    #[default]
    First,
    Last,
    Range,
    Brackets,
    Digits,
    Symbols,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CaseMode {
    #[default]
    Lower,
    Upper,
    Title,
    Sentence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DateSource {
    #[default]
    Modified,
    Created,
    Taken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Spaces {
    #[default]
    Keep,
    ToUnderscore,
    ToDash,
    ToDot,
    FromUnderscore,
    FromDash,
    FromDot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExtMode {
    #[default]
    Set,
    Lower,
    Upper,
    Remove,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Rule {
    Replace { find: String, with: String, case: bool, regex: bool, all: bool },
    /// `pos`: 1 is the first character (from the start) or after the last (from the end).
    Insert { text: String, at: At, pos: u32, from_end: bool },
    /// First / Last remove `count` characters; Range removes `count` from position `pos`
    /// (1-based, counted from the start or the end).
    Remove { mode: RemoveMode, count: u32, pos: u32, from_end: bool },
    Case { mode: CaseMode },
    Number { start: i64, step: i64, digits: u32, at: Place, sep: String, per_folder: bool },
    Date { source: DateSource, pattern: String, at: Place, sep: String },
    Cleanup { trim: bool, collapse: bool, spaces: Spaces, accents: bool, strip: bool },
    Extension { mode: ExtMode, text: String },
    Template { pattern: String },
}

/// The kinds in the order the Add step menu lists them.
pub const KINDS: [&str; 9] = ["Replace", "Insert", "Remove", "Case", "Number", "Date", "Clean up", "Extension", "Template"];

impl Rule {
    /// A new step of kind `k` (an index into `KINDS`) with useful defaults.
    pub fn new(k: usize) -> Rule {
        match k {
            0 => Rule::Replace { find: String::new(), with: String::new(), case: false, regex: false, all: true },
            1 => Rule::Insert { text: String::new(), at: At::Start, pos: 1, from_end: false },
            2 => Rule::Remove { mode: RemoveMode::First, count: 1, pos: 1, from_end: false },
            3 => Rule::Case { mode: CaseMode::Title },
            4 => Rule::Number { start: 1, step: 1, digits: 3, at: Place::End, sep: " ".into(), per_folder: false },
            5 => Rule::Date { source: DateSource::Taken, pattern: "YYYY-MM-DD".into(), at: Place::Start, sep: " ".into() },
            6 => Rule::Cleanup { trim: true, collapse: true, spaces: Spaces::Keep, accents: false, strip: true },
            7 => Rule::Extension { mode: ExtMode::Lower, text: String::new() },
            _ => Rule::Template { pattern: "{name}.{ext}".into() },
        }
    }

    pub fn kind(&self) -> usize {
        match self {
            Rule::Replace { .. } => 0,
            Rule::Insert { .. } => 1,
            Rule::Remove { .. } => 2,
            Rule::Case { .. } => 3,
            Rule::Number { .. } => 4,
            Rule::Date { .. } => 5,
            Rule::Cleanup { .. } => 6,
            Rule::Extension { .. } => 7,
            Rule::Template { .. } => 8,
        }
    }

    /// The step works on the whole name whatever its scope says (Extension, Template).
    pub fn fixed_scope(&self) -> bool {
        matches!(self, Rule::Extension { .. } | Rule::Template { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub enabled: bool,
    pub scope: Scope,
    #[serde(flatten)]
    pub rule: Rule,
}

impl Step {
    pub fn new(kind: usize) -> Step {
        Step { enabled: true, scope: Scope::Name, rule: Rule::new(kind) }
    }

    /// Ready to apply, or why it does nothing.
    pub fn compile(&self) -> Result<Compiled, String> {
        let op = match &self.rule {
            Rule::Replace { find, with, case, regex, all } => {
                if find.is_empty() {
                    Op::Nothing
                } else {
                    let pattern = if *regex { find.clone() } else { regex::escape(find) };
                    let re = regex::RegexBuilder::new(&pattern)
                        .case_insensitive(!*case)
                        .size_limit(1 << 20)
                        .build()
                        .map_err(|e| regex_error(&e))?;
                    Op::Replace { re, with: with.clone(), expand: *regex, all: *all }
                }
            }
            Rule::Template { pattern } => Op::Template(parse_template(pattern)?),
            r => Op::Plain(r.clone()),
        };
        Ok(Compiled { enabled: self.enabled, scope: self.scope, op })
    }
}

fn regex_error(e: &regex::Error) -> String {
    match e {
        regex::Error::Syntax(s) => {
            // The crate's message is a multi-line diagram; its last line says what is wrong.
            let last = s.lines().rev().find(|l| l.starts_with("error:")).unwrap_or("error: invalid pattern");
            format!("Not a valid regular expression ({})", last.trim_start_matches("error:").trim())
        }
        regex::Error::CompiledTooBig(_) => "This regular expression is too big".into(),
        _ => "Not a valid regular expression".into(),
    }
}

/// A step ready to run (its regex built, its template parsed).
#[derive(Clone, Debug)]
pub struct Compiled {
    pub enabled: bool,
    pub scope: Scope,
    op: Op,
}

#[derive(Clone, Debug)]
enum Op {
    Nothing,
    Replace { re: regex::Regex, with: String, expand: bool, all: bool },
    Template(Vec<Piece>),
    Plain(Rule),
}

impl Compiled {
    /// Does this step read the date taken (a file read per item)?
    pub fn needs_taken(&self) -> bool {
        self.enabled
            && match &self.op {
                Op::Plain(Rule::Date { source: DateSource::Taken, .. }) => true,
                Op::Template(p) => p.iter().any(|x| matches!(x, Piece::Taken(_))),
                _ => false,
            }
    }

    pub fn apply(&self, name: &mut Name, facts: &dyn Facts, counter: Counter, notes: &mut Notes) {
        if !self.enabled {
            return;
        }
        let is_dir = facts.is_dir();
        match &self.op {
            Op::Nothing => {}
            Op::Template(pieces) => {
                let full = render_template(pieces, name, facts, counter, notes);
                *name = Name::split(&full, is_dir);
            }
            Op::Plain(Rule::Extension { mode, text }) => {
                if is_dir {
                    return;
                }
                match mode {
                    ExtMode::Set => {
                        let t = text.trim_start_matches('.');
                        name.ext = if t.is_empty() { None } else { Some(t.to_string()) };
                    }
                    ExtMode::Lower => name.ext = name.ext.as_ref().map(|e| e.to_lowercase()),
                    ExtMode::Upper => name.ext = name.ext.as_ref().map(|e| e.to_uppercase()),
                    ExtMode::Remove => name.ext = None,
                }
            }
            _ => match self.scope {
                Scope::Name => {
                    let ends = name.ext.is_none();
                    name.stem = self.text(&name.stem, facts, counter, notes, ends);
                }
                Scope::Ext => {
                    if let Some(e) = &name.ext {
                        name.ext = Some(self.text(e, facts, counter, notes, true));
                    }
                }
                Scope::Both => {
                    let full = self.text(&name.full(), facts, counter, notes, true);
                    *name = Name::split(&full, is_dir);
                }
            },
        }
    }

    /// One piece of text (the scoped part) through the step. `ends`: this text ends the name.
    fn text(&self, s: &str, facts: &dyn Facts, counter: Counter, notes: &mut Notes, ends: bool) -> String {
        match &self.op {
            Op::Nothing | Op::Template(_) => s.to_string(),
            Op::Replace { re, with, expand, all } => {
                let limit = if *all { 0 } else { 1 };
                if *expand {
                    re.replacen(s, limit, with.as_str()).into_owned()
                } else {
                    re.replacen(s, limit, regex::NoExpand(with)).into_owned()
                }
            }
            Op::Plain(rule) => match rule {
                Rule::Insert { text, at, pos, from_end } => insert(s, text, *at, *pos, *from_end),
                Rule::Remove { mode, count, pos, from_end } => remove(s, *mode, *count, *pos, *from_end),
                Rule::Case { mode } => case(s, *mode),
                Rule::Number { start, step, digits, at, sep, per_folder } => {
                    let i = if *per_folder { counter.in_folder } else { counter.index } as i64;
                    let n = start.saturating_add(step.saturating_mul(i));
                    place(s, &number(n, *digits), *at, sep)
                }
                Rule::Date { source, pattern, at, sep } => {
                    let d = date(facts, *source, notes);
                    match d {
                        Some(d) => place(s, &d.format(pattern), *at, sep),
                        None => s.to_string(),
                    }
                }
                Rule::Cleanup { trim, collapse, spaces, accents, strip } => cleanup(s, *trim, *collapse, *spaces, *accents, *strip, ends),
                Rule::Replace { .. } | Rule::Extension { .. } | Rule::Template { .. } => s.to_string(),
            },
        }
    }
}

/// Apply every step to `name` in order.
pub fn apply_all(steps: &[Compiled], name: &str, facts: &dyn Facts, counter: Counter) -> (String, Notes) {
    let mut n = Name::split(name, facts.is_dir());
    let mut notes = Notes::default();
    for s in steps {
        s.apply(&mut n, facts, counter, &mut notes);
    }
    (n.full(), notes)
}

fn date(facts: &dyn Facts, source: DateSource, notes: &mut Notes) -> Option<Stamp> {
    match source {
        DateSource::Modified => facts.modified(),
        DateSource::Created => facts.created(),
        DateSource::Taken => facts.taken().or_else(|| {
            // A folder never has a date taken: its modified date stands in without a note, so it
            // is not flagged or counted as a file without one.
            if facts.is_dir() {
            } else if facts.online_only() {
                notes.taken_online = true;
            } else {
                notes.taken_fallback = true;
            }
            facts.modified()
        }),
    }
}

// ---------- the text operations ----------

fn chars(s: &str) -> Vec<char> {
    s.chars().collect()
}

fn insert(s: &str, text: &str, at: At, pos: u32, from_end: bool) -> String {
    let c = chars(s);
    let i = match at {
        At::Start => 0,
        At::End => c.len(),
        // Position 1 has no characters before it (from the start) or after it (from the end).
        At::Position => {
            let k = (pos.max(1) - 1) as usize;
            if from_end { c.len().saturating_sub(k) } else { k.min(c.len()) }
        }
    };
    let mut out: String = c[..i].iter().collect();
    out.push_str(text);
    out.extend(&c[i..]);
    out
}

fn remove(s: &str, mode: RemoveMode, count: u32, pos: u32, from_end: bool) -> String {
    let c = chars(s);
    let n = count as usize;
    match mode {
        RemoveMode::First => c[n.min(c.len())..].iter().collect(),
        RemoveMode::Last => c[..c.len().saturating_sub(n)].iter().collect(),
        RemoveMode::Range => {
            let k = (pos.max(1) - 1) as usize;
            let (a, b) = if from_end {
                let end = c.len().saturating_sub(k);
                (end.saturating_sub(n), end)
            } else {
                let a = k.min(c.len());
                (a, (a + n).min(c.len()))
            };
            c[..a].iter().chain(&c[b..]).collect()
        }
        RemoveMode::Brackets => remove_brackets(&c),
        RemoveMode::Digits => c.iter().filter(|c| !c.is_numeric()).collect(),
        RemoveMode::Symbols => c.iter().filter(|c| c.is_alphanumeric() || c.is_whitespace() || is_mark(**c)).collect(),
    }
}

/// Text in balanced ( ) [ ] { } goes with its brackets; the spaces around a removed group fold
/// into one, and none are left at the ends ("Trip (1) [hd]" -> "Trip"). Unbalanced brackets stay.
fn remove_brackets(c: &[char]) -> String {
    let mut drop = vec![false; c.len()];
    let mut stack: Vec<(char, usize)> = Vec::new();
    for (i, &ch) in c.iter().enumerate() {
        match ch {
            '(' | '[' | '{' => stack.push((ch, i)),
            ')' | ']' | '}' => {
                let open = match ch {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                // The nearest opener of the same kind closes; openers of other kinds inside it
                // that never closed go with it.
                if let Some(p) = stack.iter().rposition(|&(o, _)| o == open) {
                    let start = stack[p].1;
                    stack.truncate(p);
                    for d in &mut drop[start..=i] {
                        *d = true;
                    }
                }
            }
            _ => {}
        }
    }
    if !drop.iter().any(|&d| d) {
        return c.iter().collect();
    }
    // Rebuild: a removed group and the whitespace touching it become one space at most.
    let mut out = String::new();
    let mut gap = false;
    let mut i = 0;
    while i < c.len() {
        if drop[i] {
            gap = true;
            while out.ends_with(char::is_whitespace) {
                out.pop();
            }
            i += 1;
            continue;
        }
        if gap {
            while i < c.len() && c[i].is_whitespace() && !drop[i] {
                i += 1;
            }
            if i < c.len() && drop[i] {
                continue;
            }
            if i < c.len() && !out.is_empty() && !out.ends_with(['-', '_', '.']) && !matches!(c[i], '-' | '_' | '.') {
                out.push(' ');
            }
            gap = false;
            continue;
        }
        out.push(c[i]);
        i += 1;
    }
    out.trim().to_string()
}

fn case(s: &str, mode: CaseMode) -> String {
    match mode {
        CaseMode::Lower => s.to_lowercase(),
        CaseMode::Upper => s.to_uppercase(),
        CaseMode::Sentence => {
            // The first letter goes up, unless a digit comes first ("1st day" stays).
            let lower = s.to_lowercase();
            let mut out = String::new();
            let mut done = false;
            for ch in lower.chars() {
                if !done && ch.is_alphanumeric() {
                    done = true;
                    if ch.is_alphabetic() {
                        out.extend(ch.to_uppercase());
                        continue;
                    }
                }
                out.push(ch);
            }
            out
        }
        CaseMode::Title => title(s),
    }
}

/// A word is a run of letters and digits (an apostrophe between letters stays inside it).
/// Each word gets an upper-case first letter and lower-case rest, except words of 2 to 4
/// characters with no lower-case letter ("USB", "MP3"), which keep their capitals; when the
/// whole text has no lower-case letter at all, nothing counts as such an acronym.
fn title(s: &str) -> String {
    let c = chars(s);
    let shouting = !c.iter().any(|ch| ch.is_lowercase());
    let in_word = |i: usize| -> bool {
        let ch = c[i];
        // A decomposed accent stays in its word; so does an apostrophe after a letter or digit
        // ("80's") and before a letter.
        ch.is_alphanumeric()
            || is_mark(ch)
            || ((ch == '\'' || ch == '\u{2019}') && i > 0 && i + 1 < c.len() && (c[i - 1].is_alphanumeric() || is_mark(c[i - 1])) && c[i + 1].is_alphabetic())
    };
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if !in_word(i) {
            out.push(c[i]);
            i += 1;
            continue;
        }
        let start = i;
        while i < c.len() && in_word(i) {
            i += 1;
        }
        let word = &c[start..i];
        let acronym = !shouting && (2..=4).contains(&word.iter().filter(|&&ch| !is_mark(ch)).count()) && word.iter().any(|ch| ch.is_uppercase()) && !word.iter().any(|ch| ch.is_lowercase());
        if acronym {
            out.extend(word);
            continue;
        }
        // Marks are never case-mapped (U+0345 would turn into a capital iota).
        let mut first = true;
        for &ch in word {
            if is_mark(ch) {
                out.push(ch);
            } else if first {
                first = false;
                out.extend(ch.to_uppercase());
            } else {
                out.extend(ch.to_lowercase());
            }
        }
    }
    out
}

fn number(n: i64, digits: u32) -> String {
    let abs = n.unsigned_abs();
    let body = format!("{:0width$}", abs, width = digits.min(18) as usize);
    if n < 0 { format!("-{body}") } else { body }
}

fn place(s: &str, value: &str, at: Place, sep: &str) -> String {
    match at {
        Place::Start => format!("{value}{sep}{s}"),
        Place::End => format!("{s}{sep}{value}"),
        Place::Replace => value.to_string(),
    }
}

/// Characters Windows refuses in a name.
pub fn forbidden(c: char) -> bool {
    matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32
}

fn cleanup(s: &str, trim: bool, collapse: bool, spaces: Spaces, accents: bool, strip: bool, ends: bool) -> String {
    let mut t: String = if strip { s.chars().filter(|&c| !forbidden(c)).collect() } else { s.to_string() };
    if accents {
        t = plain_latin(&t);
    }
    t = match spaces {
        Spaces::Keep => t,
        Spaces::ToUnderscore => t.replace(' ', "_"),
        Spaces::ToDash => t.replace(' ', "-"),
        Spaces::ToDot => t.replace(' ', "."),
        Spaces::FromUnderscore => t.replace('_', " "),
        Spaces::FromDash => t.replace('-', " "),
        Spaces::FromDot => t.replace('.', " "),
    };
    if collapse {
        let mut out = String::with_capacity(t.len());
        let mut last_space = false;
        for c in t.chars() {
            let sp = c == ' ' || c == '\t' || c == '\u{a0}';
            if sp {
                if !last_space {
                    out.push(' ');
                }
            } else {
                out.push(c);
            }
            last_space = sp;
        }
        t = out;
    }
    if trim {
        t = t.trim().to_string();
    }
    if strip && ends {
        // A name may not end in a dot or a space.
        t = t.trim_end_matches(['.', ' ']).to_string();
    }
    t
}

/// A combining accent (the marks "Remove accents" strips).
fn accent(c: char) -> bool {
    let u = c as u32;
    (0x300..=0x36F).contains(&u) || (0x1AB0..=0x1AFF).contains(&u) || (0x1DC0..=0x1DFF).contains(&u) || (0x20D0..=0x20FF).contains(&u) || (0xFE20..=0xFE2F).contains(&u)
}

/// A combining mark that belongs to the letter before it (an accent, or the kana voicing
/// marks): part of a word, never case-mapped. Names copied from a Mac are decomposed (NFD).
pub fn is_mark(c: char) -> bool {
    accent(c) || matches!(c, '\u{3099}' | '\u{309A}')
}

/// Letters without their accents (é -> e, å -> a), and the Latin letters that carry no
/// accent to drop spelled out plainly (ø -> o, æ -> ae, ß -> ss). Works per character and
/// leaves one exactly as it is unless it has an accent to strip: decomposing the whole name
/// would rewrite Hangul, kana and compatibility ideographs into other code points that look
/// the same.
pub fn plain_latin(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii() {
            out.push(c);
        } else if accent(c) {
            // A decomposed name's own accent.
        } else {
            let d = decompose(&c.to_string());
            if d.chars().any(accent) {
                d.chars().filter(|&x| !accent(x)).for_each(|x| plain_char(x, &mut out));
            } else {
                plain_char(c, &mut out);
            }
        }
    }
    out
}

fn plain_char(c: char, out: &mut String) {
    match c {
        'ø' => out.push('o'),
        'Ø' => out.push('O'),
        'æ' => out.push_str("ae"),
        'Æ' => out.push_str("AE"),
        'œ' => out.push_str("oe"),
        'Œ' => out.push_str("OE"),
        'ß' => out.push_str("ss"),
        'ẞ' => out.push_str("SS"),
        'đ' | 'ð' => out.push('d'),
        'Đ' | 'Ð' => out.push('D'),
        'ł' => out.push('l'),
        'Ł' => out.push('L'),
        'þ' => out.push_str("th"),
        'Þ' => out.push_str("Th"),
        'ħ' => out.push('h'),
        'Ħ' => out.push('H'),
        'ı' => out.push('i'),
        'ŧ' => out.push('t'),
        'Ŧ' => out.push('T'),
        'ŋ' => out.push('n'),
        'Ŋ' => out.push('N'),
        _ => out.push(c),
    }
}

/// Unicode canonical decomposition (NFD), from Windows.
fn decompose(s: &str) -> String {
    use windows_sys::Win32::Globalization::{NormalizationD, NormalizeString};
    let w: Vec<u16> = s.encode_utf16().collect();
    if w.is_empty() {
        return String::new();
    }
    unsafe {
        let mut cap = NormalizeString(NormalizationD, w.as_ptr(), w.len() as i32, std::ptr::null_mut(), 0);
        for _ in 0..3 {
            if cap <= 0 {
                break;
            }
            let mut buf = vec![0u16; cap as usize];
            let n = NormalizeString(NormalizationD, w.as_ptr(), w.len() as i32, buf.as_mut_ptr(), cap);
            if n > 0 {
                return String::from_utf16_lossy(&buf[..n as usize]);
            }
            // ERROR_INSUFFICIENT_BUFFER: the call says how much it needs (as a negative estimate).
            cap = if n < 0 { -n } else { cap * 2 };
        }
    }
    s.to_string()
}

// ---------- templates ----------

#[derive(Clone, Debug, PartialEq)]
enum Piece {
    Text(String),
    Name,
    Ext,
    N(u32),
    Parent,
    Date(String),
    Taken(String),
    Size,
}

fn parse_template(p: &str) -> Result<Vec<Piece>, String> {
    let mut out = Vec::new();
    let mut text = String::new();
    let mut it = p.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        match c {
            '{' if matches!(it.peek(), Some((_, '{'))) => {
                it.next();
                text.push('{');
            }
            '}' if matches!(it.peek(), Some((_, '}'))) => {
                it.next();
                text.push('}');
            }
            '{' => {
                let Some(end) = p[i..].find('}') else {
                    return Err("A { has no closing }".into());
                };
                let field = &p[i + 1..i + end];
                while let Some((j, _)) = it.peek() {
                    if *j <= i + end {
                        it.next();
                    } else {
                        break;
                    }
                }
                if !text.is_empty() {
                    out.push(Piece::Text(std::mem::take(&mut text)));
                }
                let (key, arg) = match field.split_once(':') {
                    Some((k, a)) => (k.trim(), Some(a)),
                    None => (field.trim(), None),
                };
                out.push(match (key, arg) {
                    ("name", None) => Piece::Name,
                    ("ext", None) => Piece::Ext,
                    ("parent", None) => Piece::Parent,
                    ("size", None) => Piece::Size,
                    ("n", None) => Piece::N(1),
                    ("n", Some(d)) => match d.trim().parse::<u32>() {
                        Ok(d) if d <= 18 => Piece::N(d),
                        _ => return Err(format!("{{n:{d}}}: the digits must be a number from 0 to 18")),
                    },
                    ("date", a) => Piece::Date(a.unwrap_or("YYYY-MM-DD").to_string()),
                    ("taken", a) => Piece::Taken(a.unwrap_or("YYYY-MM-DD").to_string()),
                    _ => return Err(format!("Unknown field {{{field}}}: use name, ext, n, parent, date, taken or size")),
                });
            }
            '}' => return Err("A } has no opening {".into()),
            c => text.push(c),
        }
    }
    if !text.is_empty() {
        out.push(Piece::Text(text));
    }
    Ok(out)
}

fn render_template(pieces: &[Piece], name: &Name, facts: &dyn Facts, counter: Counter, notes: &mut Notes) -> String {
    let mut out = String::new();
    for (k, p) in pieces.iter().enumerate() {
        match p {
            Piece::Text(t) => {
                // "{name}.{ext}" on a name without an extension: no dangling dot.
                let ext_empty = matches!(pieces.get(k + 1), Some(Piece::Ext)) && name.ext.as_deref().unwrap_or("").is_empty();
                if ext_empty && t.ends_with('.') {
                    out.push_str(&t[..t.len() - 1]);
                } else {
                    out.push_str(t);
                }
            }
            Piece::Name => out.push_str(&name.stem),
            Piece::Ext => out.push_str(name.ext.as_deref().unwrap_or("")),
            Piece::N(d) => out.push_str(&number(counter.index as i64 + 1, *d)),
            Piece::Parent => out.push_str(&facts.parent()),
            Piece::Size => out.push_str(&facts.size().to_string()),
            Piece::Date(f) => {
                if let Some(d) = facts.modified() {
                    out.push_str(&d.format(f));
                }
            }
            Piece::Taken(f) => {
                if let Some(d) = date(facts, DateSource::Taken, notes) {
                    out.push_str(&d.format(f));
                }
            }
        }
    }
    out
}
