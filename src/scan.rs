//! What gets renamed: a folder's contents (with its subfolders or not) or exactly the items
//! dropped on the window, plus every other name in those folders (a new name must not take
//! one of them). Then the view of it: files, folders or both, the wildcard filter, the order.

use crate::names::fold;
use crate::exif;
use crate::fsx::{self, Found};
use crate::rules::Stamp;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// More than this many items in one listing is refused (a whole drive by mistake).
pub const MAX_ITEMS: usize = 200_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Folder { path: PathBuf, subfolders: bool },
    Items(Vec<PathBuf>),
}

#[derive(Debug)]
pub struct Entry {
    pub name: String,
    /// Index into `Listing::folders`.
    pub folder: u32,
    pub is_dir: bool,
    pub is_link: bool,
    pub hidden: bool,
    /// Part of what was loaded; false for the other names of its folder, which are only there
    /// so a new name cannot take them.
    pub in_source: bool,
    pub size: u64,
    pub modified: u64,
    pub created: u64,
    pub wide: Vec<u16>,
    /// See `Found::lossy`: such an entry is never renamed (its name still counts for clashes).
    pub lossy: bool,
    /// An online-only cloud file (`Found::online_only`): never opened, so it has no date taken.
    pub online: bool,
    taken: OnceLock<Option<Stamp>>,
}

#[derive(Clone, Debug)]
pub struct Folder {
    pub path: PathBuf,
    /// Shown before names when the list spans folders ("" for the top one).
    pub rel: String,
    /// The folder's own name (`{parent}`).
    pub name: String,
    /// The entry that is this folder, when it is in the listing (a subfolder).
    pub entry: Option<u32>,
}

#[derive(Debug, Default)]
pub struct Listing {
    pub source: Option<Source>,
    pub folders: Vec<Folder>,
    pub entries: Vec<Entry>,
    /// Subfolders that could not be read.
    pub unreadable: Vec<PathBuf>,
}

impl Listing {
    pub fn path(&self, e: u32) -> PathBuf {
        let en = &self.entries[e as usize];
        self.folders[en.folder as usize].path.join(&en.name)
    }

    /// EXIF DateTimeOriginal, read on first ask and kept. An online-only file is never read
    /// (X15WFS-3: OneDrive would download the whole photo just to show the preview): None. Nor is
    /// a link (a symbolic link or junction listed in the folder): opening it would open its target,
    /// which may be on another drive or on a share (a network contact with the person's sign-in;
    /// audit B-Rename-1): None, so it sorts and dates by its modified date, as a photo without a
    /// date does.
    pub fn taken(&self, e: u32) -> Option<Stamp> {
        let en = &self.entries[e as usize];
        *en.taken.get_or_init(|| if may_read_taken(en) { exif::read_taken(&self.path(e)) } else { None })
    }

    /// The date taken of entry `e` as read by someone else (the command line reads it through its
    /// path guard, src/cli.rs), kept as if `taken` had read it; a date already read stays. Only an
    /// entry `may_read_taken` allows takes one: any other keeps None.
    pub fn set_taken(&self, e: u32, taken: Option<Stamp>) {
        let en = &self.entries[e as usize];
        let _ = en.taken.set(if may_read_taken(en) { taken } else { None });
    }

    pub fn source_count(&self) -> usize {
        self.entries.iter().filter(|e| e.in_source).count()
    }
}

/// Whether an entry's date taken may be read from its file: a file (no folder, no link), not
/// online-only, of a kind that has one.
pub fn may_read_taken(en: &Entry) -> bool {
    !en.is_dir && !en.is_link && !en.online && exif::may_have_date(&en.name)
}

impl Entry {
    /// An entry with only a name (tests that build a listing by hand).
    pub fn new(name: &str, folder: u32, is_dir: bool) -> Entry {
        let attrs = if is_dir { fsx::ATTR_DIRECTORY } else { 0 };
        entry(Found { name: name.into(), attrs, reparse_tag: 0, size: 0, modified: 0, created: 0, lossy: false }, folder, true)
    }
}

fn entry(f: Found, folder: u32, in_source: bool) -> Entry {
    let wide = fsx::wide(&f.name);
    Entry {
        is_dir: f.is_dir(),
        is_link: f.is_link(),
        hidden: f.hidden(),
        online: f.online_only(),
        size: if f.is_dir() { 0 } else { f.size },
        modified: f.modified,
        created: f.created,
        lossy: f.lossy,
        name: f.name,
        folder,
        in_source,
        wide,
        taken: OnceLock::new(),
    }
}

fn plain(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(2) | Some(3) => "it does not exist".into(),
        Some(5) => "access denied".into(),
        Some(21) => "the drive is not ready".into(),
        Some(53) | Some(67) => "the network path was not found".into(),
        Some(267) => "it is not a folder".into(),
        _ => e.to_string(),
    }
}

/// How a folder's error starts when Windows says it is not there.
pub const NO_FOLDER: &str = "No folder at";
/// How it starts when the folder is on a removable drive with no disk in it.
pub const NO_DISK: &str = "No disk in the drive of";

/// The last folder at start failed only because it is not there now (gone, or its card or disc
/// out): the start says nothing, the path stays in the field. Anything else is told.
pub fn quiet_at_start(error: &str) -> bool {
    error.starts_with(NO_FOLDER) || error.starts_with(NO_DISK)
}

/// Read the source. `show_hidden` off: hidden and system subfolders are not gone into.
/// `cancelled` is asked now and then; a newer load makes this one give up.
pub fn scan(source: &Source, show_hidden: bool, cancelled: &dyn Fn() -> bool) -> Result<Listing, String> {
    match source {
        Source::Folder { path, subfolders } => scan_folder(source, path, *subfolders, show_hidden, cancelled),
        Source::Items(paths) => scan_items(source, paths, cancelled),
    }
}

fn scan_folder(source: &Source, path: &Path, subfolders: bool, show_hidden: bool, cancelled: &dyn Fn() -> bool) -> Result<Listing, String> {
    // A path Rust cannot spell: its lossy spelling may be another folder's (RR-7, C17).
    if path.to_str().is_none() {
        return Err(format!("{} has a character in its name VibeRename cannot read; rename it in Explorer", path.display()));
    }
    let root = fsx::normalize(path);
    // "No folder" only when Windows says it is not there; anything else is "could not read"
    // (a share that does not answer, a drive not ready: unknown, not gone; C23).
    match fsx::attrs(&root) {
        Ok(a) if a & fsx::ATTR_DIRECTORY != 0 => {}
        Ok(_) => return Err(format!("{} is a file, not a folder", root.display())),
        Err(e) if fsx::is_gone(&e) => return Err(format!("{NO_FOLDER} {}", root.display())),
        Err(e) if fsx::no_media(&root, &e) => return Err(format!("{NO_DISK} {}", root.display())),
        Err(e) => return Err(format!("Could not read {}: {}", root.display(), plain(&e))),
    }
    let mut l = Listing { source: Some(source.clone()), ..Listing::default() };
    let root_name = root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| root.display().to_string());
    // Depth first, children in Explorer's order: folder indices are the order the list shows.
    let mut stack: Vec<(PathBuf, String, String, Option<u32>)> = vec![(root.clone(), String::new(), root_name, None)];
    let mut count = 0usize;
    while let Some((dir, rel, name, entry_ix)) = stack.pop() {
        if cancelled() {
            return Err("cancelled".into());
        }
        let found = match fsx::list(&dir) {
            Ok(f) => f,
            Err(e) if l.folders.is_empty() => return Err(format!("Could not read {}: {}", dir.display(), plain(&e))),
            Err(_) => {
                l.unreadable.push(dir);
                continue;
            }
        };
        let fi = l.folders.len() as u32;
        l.folders.push(Folder { path: dir.clone(), rel: rel.clone(), name, entry: entry_ix });
        let mut subs: Vec<(Vec<u16>, String, u32)> = Vec::new();
        for f in found {
            count += 1;
            if count > MAX_ITEMS {
                return Err(format!("More than {} items: pick a smaller folder", group(MAX_ITEMS)));
            }
            let go_in = subfolders && f.is_dir() && !f.is_link() && (show_hidden || !f.hidden());
            let ix = l.entries.len() as u32;
            if go_in && f.lossy {
                // Its path cannot be spelled from the lossy name (it would reach another
                // folder, or none): not gone into, and said (RR-7, C17).
                l.unreadable.push(dir.join(&f.name));
            } else if go_in {
                subs.push((fsx::wide(&f.name), f.name.clone(), ix));
            }
            l.entries.push(entry(f, fi, true));
        }
        let rank = fsx::natural_ranks(&subs.iter().map(|s| &s.0[..]).collect::<Vec<_>>());
        let mut subs: Vec<_> = subs.into_iter().zip(rank).collect();
        subs.sort_by_key(|s| s.1);
        for ((_, n, ix), _) in subs.into_iter().rev() {
            let r = if rel.is_empty() { n.clone() } else { format!("{rel}\\{n}") };
            stack.push((dir.join(&n), r, n, Some(ix)));
        }
    }
    Ok(l)
}

fn scan_items(source: &Source, paths: &[PathBuf], cancelled: &dyn Fn() -> bool) -> Result<Listing, String> {
    let mut l = Listing { source: Some(source.clone()), ..Listing::default() };
    // The dropped items, by folder (first seen first), each name once. Keys are made once per
    // item and looked up, never compared pairwise: 20 000 dropped files stay quick (C47).
    let mut parents: Vec<(PathBuf, Vec<Found>, HashSet<String>)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for (k, p) in paths.iter().enumerate() {
        if k % 1024 == 0 && cancelled() {
            return Err("cancelled".into());
        }
        // A path Rust cannot spell (a lone surrogate): refused, as such a folder is never gone
        // into either. Its lossy spelling can be another file's real path (RR-7, C17).
        if p.to_str().is_none() {
            l.unreadable.push(p.clone());
            continue;
        }
        let p = fsx::normalize(p);
        let (Some(parent), Ok(f)) = (p.parent(), fsx::stat(&p)) else {
            l.unreadable.push(p.clone());
            continue;
        };
        let k = fold(&parent.to_string_lossy());
        let i = *at.entry(k).or_insert_with(|| {
            parents.push((parent.to_path_buf(), Vec::new(), HashSet::new()));
            parents.len() - 1
        });
        if parents[i].2.insert(fold(&f.name)) {
            parents[i].1.push(f);
        }
    }
    if parents.is_empty() {
        return Err("None of the dropped items could be read".into());
    }
    let many = parents.len() > 1;
    let mut count = 0;
    for (dir, dropped, _) in parents {
        if cancelled() {
            return Err("cancelled".into());
        }
        let fi = l.folders.len() as u32;
        let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| dir.display().to_string());
        l.folders.push(Folder { rel: if many { dir.display().to_string() } else { String::new() }, path: dir.clone(), name, entry: None });
        let wanted: HashMap<String, Found> = dropped.into_iter().map(|f| (fold(&f.name), f)).collect();
        // The rest of the folder is listed too, for the clash check; if it cannot be, the
        // dropped items alone (a rename still never replaces anything).
        let all = fsx::list(&dir).unwrap_or_default();
        let mut seen = 0;
        for f in all {
            let mine = wanted.contains_key(&fold(&f.name));
            seen += mine as usize;
            count += 1;
            if count > MAX_ITEMS {
                return Err(format!("More than {} items: drop fewer", group(MAX_ITEMS)));
            }
            l.entries.push(entry(f, fi, mine));
        }
        if seen < wanted.len() {
            let here: HashSet<String> = l.entries.iter().filter(|e| e.folder == fi).map(|e| fold(&e.name)).collect();
            for (k, f) in wanted {
                if !here.contains(&k) {
                    l.entries.push(entry(f, fi, true));
                }
            }
        }
    }
    Ok(l)
}

/// 1 204 (no-break space between groups of three).
pub fn group(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push('\u{a0}');
        }
        out.push(c);
    }
    out
}

// ---------- the view ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum What {
    #[default]
    Files,
    Folders,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortKey {
    #[default]
    Name,
    Modified,
    Taken,
    Size,
    Extension,
}

pub const SORT_NAMES: [&str; 5] = ["Name", "Date modified", "Date taken", "Size", "Extension"];

impl SortKey {
    pub fn from_index(i: i32) -> SortKey {
        match i {
            1 => SortKey::Modified,
            2 => SortKey::Taken,
            3 => SortKey::Size,
            4 => SortKey::Extension,
            _ => SortKey::Name,
        }
    }
    pub fn index(self) -> i32 {
        self as i32
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ViewOpts {
    pub what: What,
    pub filter: String,
    pub show_hidden: bool,
    pub sort: SortKey,
    pub asc: bool,
}

/// `*.jpg;*.jpeg`: `;` or `,` between patterns, `*` and `?` as wildcards, case-blind. A pattern
/// with no wildcard matches names that contain it.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    pats: Vec<(Vec<char>, bool)>,
}

impl Filter {
    pub fn new(text: &str) -> Filter {
        let pats = text
            .split([';', ','])
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .map(|p| (fold(p).chars().collect::<Vec<char>>(), p.contains(['*', '?'])))
            .collect();
        Filter { pats }
    }

    pub fn is_empty(&self) -> bool {
        self.pats.is_empty()
    }

    pub fn matches(&self, name: &str) -> bool {
        if self.pats.is_empty() {
            return true;
        }
        let n: Vec<char> = fold(name).chars().collect();
        self.pats.iter().any(|(p, wild)| if *wild { wildcard(p, &n) } else { contains(&n, p) })
    }
}

fn contains(hay: &[char], needle: &[char]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

/// Glob match with `*` (any run) and `?` (one character), linear-time backtracking.
fn wildcard(p: &[char], s: &[char]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, si));
            pi += 1;
        } else if let Some((sp, ss)) = star {
            pi = sp + 1;
            si = ss + 1;
            star = Some((sp, ss + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

fn ext_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 => &name[i + 1..],
        _ => "",
    }
}

/// The entries the list shows, in its order: folder by folder (the top one first), folders
/// before files, then by the sort key (ties by name). Descending reverses the key, never the
/// grouping.
pub fn view(l: &Listing, o: &ViewOpts) -> Vec<u32> {
    let filter = Filter::new(&o.filter);
    let mut v: Vec<u32> = (0..l.entries.len() as u32)
        .filter(|&i| {
            let e = &l.entries[i as usize];
            e.in_source
                && (o.show_hidden || !e.hidden)
                && match o.what {
                    What::Files => !e.is_dir,
                    What::Folders => e.is_dir,
                    What::Both => true,
                }
                && filter.matches(&e.name)
        })
        .collect();
    if o.sort == SortKey::Taken {
        for &i in &v {
            let _ = l.taken(i);
        }
    }
    // Names (and extensions) as ranks in Explorer's order, so the sort below only ever sees total
    // orders (StrCmpLogicalW is not one: RR-1). Indexed by entry.
    let ranks = |w: Vec<&[u16]>| -> Vec<u32> {
        let mut by_entry = vec![0; l.entries.len()];
        for (&i, r) in v.iter().zip(fsx::natural_ranks(&w)) {
            by_entry[i as usize] = r;
        }
        by_entry
    };
    let name_rank = ranks(v.iter().map(|&i| &l.entries[i as usize].wide[..]).collect());
    let ext_wide: Vec<Vec<u16>> = if o.sort == SortKey::Extension { v.iter().map(|&i| fsx::wide(ext_of(&l.entries[i as usize].name))).collect() } else { Vec::new() };
    let ext_rank = if o.sort == SortKey::Extension { ranks(ext_wide.iter().map(|x| &x[..]).collect()) } else { Vec::new() };
    let by_key = |a: u32, b: u32| -> Ordering {
        let (x, y) = (&l.entries[a as usize], &l.entries[b as usize]);
        match o.sort {
            SortKey::Name => Ordering::Equal,
            SortKey::Modified => x.modified.cmp(&y.modified),
            SortKey::Size => x.size.cmp(&y.size),
            SortKey::Taken => {
                // No date taken: the modified date stands in (as in the Date step).
                let tx = l.taken(a).or_else(|| fsx::local_stamp(x.modified));
                let ty = l.taken(b).or_else(|| fsx::local_stamp(y.modified));
                tx.cmp(&ty)
            }
            SortKey::Extension => ext_rank[a as usize].cmp(&ext_rank[b as usize]),
        }
        .then_with(|| name_rank[a as usize].cmp(&name_rank[b as usize]))
    };
    v.sort_by(|&a, &b| {
        let (x, y) = (&l.entries[a as usize], &l.entries[b as usize]);
        let k = by_key(a, b);
        x.folder.cmp(&y.folder).then(y.is_dir.cmp(&x.is_dir)).then(if o.asc { k } else { k.reverse() })
    });
    v
}
