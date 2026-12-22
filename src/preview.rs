//! The live preview: the listing seen through the view (what, filter, order), every included
//! item through the steps, every new name checked. Pure work on shared data, so it runs on its
//! own thread: the newest request replaces any waiting one and aborts one under way, so typing
//! into a step with 20 000 files loaded never waits for an outdated preview.

use crate::names::{self, Slot};
use crate::fsx;
use crate::rules::{self, Compiled, Counter, Facts, Stamp};
use crate::scan::{self, Listing, ViewOpts};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Clone)]
pub struct Job {
    pub seq: u64,
    pub listing: Arc<Listing>,
    pub view: ViewOpts,
    /// Entry indices the user unchecked.
    pub excluded: Arc<HashSet<u32>>,
    pub steps: Arc<Vec<Compiled>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    Unchanged,
    Conflict,
    Invalid,
    Excluded,
    /// Ok, but a date taken was asked for and the modified date stood in.
    Fallback,
    /// Ok, but a date taken was asked for and the file is online-only, so it was not opened
    /// (that would download it): the modified date stood in.
    Online,
}

impl Status {
    pub fn text(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Unchanged => "unchanged",
            Status::Conflict => "conflict",
            Status::Invalid => "invalid",
            Status::Excluded => "left out",
            Status::Fallback => "no EXIF",
            Status::Online => "online-only",
        }
    }

    /// Will this row be renamed?
    pub fn renames(self) -> bool {
        matches!(self, Status::Ok | Status::Fallback | Status::Online)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub entry: u32,
    pub new: String,
    pub status: Status,
    pub hint: String,
    /// The new name's unchanged head and tail, in characters (the rest is what changed).
    pub keep_head: u32,
    pub keep_tail: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub files: usize,
    pub folders: usize,
    pub included: usize,
    pub renamed: usize,
    pub conflicts: usize,
    pub invalid: usize,
    pub fallback: usize,
    /// Online-only files that were dated by their modified date without being opened.
    pub online: usize,
}

pub struct Preview {
    pub seq: u64,
    pub listing: Arc<Listing>,
    pub rows: Vec<Row>,
    pub counts: Counts,
}

impl Preview {
    pub fn empty(listing: Arc<Listing>) -> Preview {
        Preview { seq: 0, listing, rows: Vec::new(), counts: Counts::default() }
    }

    /// Can the batch go: something to rename and nothing wrong among the included items.
    pub fn clean(&self) -> bool {
        self.counts.renamed > 0 && self.counts.conflicts == 0 && self.counts.invalid == 0
    }
}

/// An entry's facts for the steps.
pub struct ItemFacts<'a> {
    pub l: &'a Listing,
    pub e: u32,
}

impl Facts for ItemFacts<'_> {
    fn is_dir(&self) -> bool {
        self.l.entries[self.e as usize].is_dir
    }
    fn size(&self) -> u64 {
        self.l.entries[self.e as usize].size
    }
    fn modified(&self) -> Option<Stamp> {
        fsx::local_stamp(self.l.entries[self.e as usize].modified)
    }
    fn created(&self) -> Option<Stamp> {
        fsx::local_stamp(self.l.entries[self.e as usize].created)
    }
    fn taken(&self) -> Option<Stamp> {
        self.l.taken(self.e)
    }
    fn online_only(&self) -> bool {
        self.l.entries[self.e as usize].online
    }
    fn parent(&self) -> String {
        self.l.folders[self.l.entries[self.e as usize].folder as usize].name.clone()
    }
}

fn utf16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The unchanged head and tail of `new` against `old`, in characters, never overlapping.
pub fn keep(old: &str, new: &str) -> (u32, u32) {
    let (a, b): (Vec<char>, Vec<char>) = (old.chars().collect(), new.chars().collect());
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let room = a.len().min(b.len()) - head;
    let tail = a.iter().rev().zip(b.iter().rev()).take(room).take_while(|(x, y)| x == y).count();
    (head as u32, tail as u32)
}

/// The preview for `job`, or None when `cancelled` said stop on the way.
pub fn compute(job: &Job, order: &[u32], cancelled: &dyn Fn() -> bool) -> Option<Preview> {
    let l = &*job.listing;
    let mut rows: Vec<Row> = Vec::with_capacity(order.len());
    let mut index = 0u64;
    let mut in_folder: HashMap<u32, u64> = HashMap::new();
    let mut notes: Vec<rules::Notes> = Vec::with_capacity(order.len());
    for (k, &e) in order.iter().enumerate() {
        if k % 256 == 0 && cancelled() {
            return None;
        }
        let en = &l.entries[e as usize];
        if job.excluded.contains(&e) {
            rows.push(Row { entry: e, new: en.name.clone(), status: Status::Excluded, hint: String::new(), keep_head: 0, keep_tail: 0 });
            notes.push(rules::Notes::default());
            continue;
        }
        let f = in_folder.entry(en.folder).or_insert(0);
        let counter = Counter { index, in_folder: *f };
        index += 1;
        *f += 1;
        let (new, n) = rules::apply_all(&job.steps, &en.name, &ItemFacts { l, e }, counter);
        notes.push(n);
        rows.push(Row { entry: e, new, status: Status::Ok, hint: String::new(), keep_head: 0, keep_tail: 0 });
    }
    if cancelled() {
        return None;
    }

    // Where each row is, and what each entry ends up named.
    let mut row_of: HashMap<u32, usize> = HashMap::with_capacity(rows.len());
    for (i, r) in rows.iter().enumerate() {
        row_of.insert(r.entry, i);
    }
    // (A left-out row carries its own name as its new one.)
    let final_name = |e: u32| -> &str {
        match row_of.get(&e) {
            Some(&i) => &rows[i].new,
            None => &l.entries[e as usize].name,
        }
    };
    // Each folder's full path at the end, in UTF-16 units (a renamed folder changes its children's).
    let mut folder_len: Vec<usize> = Vec::with_capacity(l.folders.len());
    for f in &l.folders {
        let n = match f.entry {
            Some(e) => folder_len[l.entries[e as usize].folder as usize] + 1 + utf16(final_name(e)),
            None => utf16(&f.path.to_string_lossy()),
        };
        folder_len.push(n);
    }
    let mut by_folder: Vec<Vec<u32>> = vec![Vec::new(); l.folders.len()];
    for (e, en) in l.entries.iter().enumerate() {
        by_folder[en.folder as usize].push(e as u32);
    }

    let mut status: Vec<(Status, String)> = Vec::with_capacity(rows.len());
    for (i, r) in rows.iter().enumerate() {
        let en = &l.entries[r.entry as usize];
        let st = if r.status == Status::Excluded {
            (Status::Excluded, String::new())
        } else if r.new == en.name {
            (Status::Unchanged, String::new())
        } else if en.lossy {
            (Status::Invalid, "This name holds a character VibeRename cannot read; rename it in Explorer".into())
        } else if !crate::apply::journal_name(&en.name) {
            // Written by another system (`12:30.jpg`): no rename here can reach it, and the journal
            // takes no such name, so with it in the batch Undo would be lost for every item.
            (Status::Invalid, "Its name now holds a character Windows does not allow, so VibeRename cannot rename it".into())
        } else if let Some(p) = names::name_problem(&r.new) {
            (Status::Invalid, p.hint())
        } else if let Some(p) = names::path_problem(folder_len[en.folder as usize] + 1 + utf16(&r.new)) {
            (Status::Invalid, p.hint())
        } else if notes[i].taken_online {
            (Status::Online, "Online-only (kept in the cloud): not opened, since that would download it, so its modified date was used".into())
        } else if notes[i].taken_fallback {
            (Status::Fallback, "No date taken in this file: its modified date was used".into())
        } else {
            (Status::Ok, String::new())
        };
        status.push(st);
    }
    if cancelled() {
        return None;
    }
    // Clashes, folder by folder, against every name in it (shown or not).
    for members in &by_folder {
        let renamed_here = members.iter().any(|e| row_of.get(e).is_some_and(|&i| matches!(status[i].0, Status::Ok | Status::Fallback | Status::Online | Status::Invalid)));
        if !renamed_here {
            continue;
        }
        let slots: Vec<Slot> = members
            .iter()
            .map(|&e| {
                let new = row_of.get(&e).and_then(|&i| matches!(status[i].0, Status::Ok | Status::Fallback | Status::Online | Status::Invalid).then(|| rows[i].new.as_str()));
                Slot { current: &l.entries[e as usize].name, new }
            })
            .collect();
        for (k, clash) in names::clashes(&slots).into_iter().enumerate() {
            let Some(other) = clash else { continue };
            let e = members[k];
            let i = row_of[&e];
            if status[i].0 == Status::Invalid {
                continue; // one problem at a time: the name is no good anyway
            }
            let o = members[other];
            let oname = &l.entries[o as usize].name;
            let hint = match row_of.get(&o) {
                Some(_) if slots[other].new.is_some() => format!("Another item would also be named {}", rows[i].new),
                Some(&j) if rows[j].status == Status::Excluded => format!("{oname} is left out, so it keeps that name"),
                Some(_) => format!("{oname} keeps that name"),
                None => format!("{oname} already exists in this folder"),
            };
            status[i] = (Status::Conflict, hint);
        }
    }

    let mut counts = Counts::default();
    for (r, (st, hint)) in rows.iter_mut().zip(status) {
        let en = &l.entries[r.entry as usize];
        if en.is_dir {
            counts.folders += 1;
        } else {
            counts.files += 1;
        }
        if st != Status::Excluded {
            counts.included += 1;
        }
        match st {
            Status::Ok => counts.renamed += 1,
            Status::Fallback => {
                counts.renamed += 1;
                counts.fallback += 1;
            }
            Status::Online => {
                counts.renamed += 1;
                counts.online += 1;
            }
            Status::Conflict => counts.conflicts += 1,
            Status::Invalid => counts.invalid += 1,
            _ => {}
        }
        if matches!(st, Status::Ok | Status::Fallback | Status::Online | Status::Conflict | Status::Invalid) {
            let (h, t) = keep(&en.name, &r.new);
            r.keep_head = h;
            r.keep_tail = t;
        }
        r.status = st;
        r.hint = hint;
    }
    Some(Preview { seq: job.seq, listing: job.listing.clone(), rows, counts })
}

/// Where a listing's folders, VibeRename's own folders and the exe's folder really are, asked of
/// the file system once per listing on the scan's worker (`own_places`), so `keep_own` knows them
/// however they were spelled (`\\?\`, a junction, a `subst` drive, a short name), as the command
/// line does (`cli_guard::inside`). Empty: nothing known, the text alone decides.
#[derive(Clone, Debug, Default)]
pub struct OwnPlaces {
    /// Each listing folder's final path (`fsx::final_path`), None where Windows gave none.
    folders: Vec<Option<std::path::PathBuf>>,
    /// Each listing folder that is one of the own folders or inside one by identity: it or a
    /// folder on its way up is the same folder as one of them.
    inside: Vec<bool>,
    /// The own folders' and the exe folder's final paths.
    own: Vec<std::path::PathBuf>,
    exe_dir: Option<std::path::PathBuf>,
}

/// `OwnPlaces` of listing `l`. Each folder at the top of the listing (one whose folder above is not
/// listed) is opened; a folder the scan went into below another is that one's final path and its
/// name, as the scan never goes through a link.
pub fn own_places(l: &Listing, own: &[std::path::PathBuf], exe_dir: Option<&std::path::Path>) -> OwnPlaces {
    use crate::plan::key;
    // An own folder is opened as itself: one that is a link is skipped (its text still counts in
    // `keep_own`), so nothing is read through a link put there, which may lead to a server. One not
    // on this PC (a profile kept on a server) is not opened either, as the command line does not:
    // a server that is away would hold up every listing.
    let own: Vec<(std::path::PathBuf, Option<(u64, u128)>)> = own.iter().filter(|o| crate::cli_guard::on_this_pc(o)).filter_map(|o| fsx::final_path_not_a_link(o)).collect();
    let ids: Vec<(u64, u128)> = own.iter().filter_map(|(_, id)| *id).collect();
    let index: HashMap<String, usize> = l.folders.iter().enumerate().map(|(i, f)| (key(&f.path), i)).collect();
    let mut folders: Vec<Option<std::path::PathBuf>> = Vec::with_capacity(l.folders.len());
    let mut inside: Vec<bool> = Vec::with_capacity(l.folders.len());
    for (i, f) in l.folders.iter().enumerate() {
        let above = f.path.parent().and_then(|p| index.get(&key(p))).copied().filter(|&j| j < i);
        if let (Some(j), Some(name)) = (above, f.path.file_name()) {
            folders.push(folders[j].as_ref().map(|a| a.join(name)));
            inside.push(inside[j]);
            continue;
        }
        let at = fsx::final_path(&f.path);
        let mut up = Some(at.as_deref().unwrap_or(f.path.as_path()));
        let mut found = false;
        while let Some(d) = up.filter(|_| !ids.is_empty() && !found) {
            found = fsx::identity(d).is_some_and(|id| ids.contains(&id));
            up = d.parent();
        }
        folders.push(at);
        inside.push(found);
    }
    // The exe's folder only matters where a file named like the portable marker is listed.
    let marker = l.entries.iter().any(|e| !e.is_dir && crate::portable::is_marker(e.name.as_ref()));
    OwnPlaces { folders, inside, own: own.into_iter().map(|(o, _)| o).collect(), exe_dir: exe_dir.filter(|_| marker).and_then(fsx::final_path) }
}

/// VibeRename's own files kept out of the window's rename, as the command line keeps them out
/// (`untouchable` in src/cli.rs): an item inside one of its own folders (`own`: the settings and
/// local data folders in use), a folder that is one of them or holds one (renaming it would move
/// them), and a portable copy's `portable` file beside the exe (`exe_dir`), which keeps it
/// portable. Each such row that would be renamed becomes invalid with a note, so Rename stays
/// off. By where the file system says each folder is (`at`, made for this listing by
/// `own_places`), and by the paths' text, case-blind, as the second net.
pub fn keep_own(p: &mut Preview, own: &[std::path::PathBuf], exe_dir: Option<&std::path::Path>, at: &OwnPlaces) {
    use crate::plan::key;
    let under = |dir: &str, root: &str| !root.is_empty() && (dir == root || dir.strip_prefix(root).is_some_and(|rest| rest.starts_with('\\')));
    let own: Vec<String> = own.iter().map(|o| key(o)).filter(|o| !o.is_empty()).collect();
    let exe_dir = exe_dir.map(key);
    let l = p.listing.clone();
    // What the file system says, only when it was asked about this very listing.
    let at = if at.folders.len() == l.folders.len() { at } else { &OwnPlaces::default() };
    let own_at: Vec<String> = at.own.iter().map(|o| key(o)).collect();
    let exe_at = at.exe_dir.as_deref().map(key);
    let final_of = |f: u32| at.folders.get(f as usize).and_then(|p| p.as_ref());
    let mut inside: HashMap<u32, bool> = HashMap::new();
    for r in &mut p.rows {
        if !matches!(r.status, Status::Ok | Status::Fallback | Status::Online | Status::Conflict) {
            continue;
        }
        let e = &l.entries[r.entry as usize];
        let folder = key(&l.folders[e.folder as usize].path);
        let folder_at = final_of(e.folder).map(|f| key(f));
        let in_own = *inside.entry(e.folder).or_insert_with(|| {
            own.iter().any(|o| under(&folder, o)) || at.inside.get(e.folder as usize) == Some(&true) || folder_at.as_deref().is_some_and(|f| own_at.iter().any(|o| under(f, o)))
        });
        let item = key(&l.path(r.entry));
        let item_at = final_of(e.folder).map(|f| key(&f.join(&e.name)));
        let holds = |own: &[String], item: &str| own.iter().any(|o| under(o, item));
        let marker = !e.is_dir && crate::portable::is_marker(e.name.as_ref()) && (exe_dir.as_deref() == Some(folder.as_str()) || (exe_at.is_some() && exe_at == folder_at));
        let hint = if in_own {
            "Inside VibeRename's own folders, which it does not rename"
        } else if e.is_dir && (holds(&own, &item) || item_at.as_deref().is_some_and(|i| holds(&own_at, i))) {
            "Holds VibeRename's own folders, which renaming would move"
        } else if marker {
            "The file that keeps this copy of VibeRename portable"
        } else {
            continue;
        };
        let c = &mut p.counts;
        match r.status {
            Status::Ok => c.renamed -= 1,
            Status::Fallback => {
                c.renamed -= 1;
                c.fallback -= 1;
            }
            Status::Online => {
                c.renamed -= 1;
                c.online -= 1;
            }
            _ => c.conflicts -= 1,
        }
        c.invalid += 1;
        r.status = Status::Invalid;
        r.hint = hint.into();
    }
}

/// The preview thread. `submit` hands it the newest job; `deliver` gets each finished preview.
pub struct Worker {
    shared: Arc<Shared>,
}

struct Shared {
    job: Mutex<Option<Job>>,
    ready: Condvar,
    latest: AtomicU64,
    stop: AtomicBool,
}

impl Worker {
    pub fn new(deliver: impl Fn(Preview) + Send + 'static) -> Worker {
        let shared = Arc::new(Shared { job: Mutex::new(None), ready: Condvar::new(), latest: AtomicU64::new(0), stop: AtomicBool::new(false) });
        let s = shared.clone();
        std::thread::Builder::new()
            .name("preview".into())
            .spawn(move || {
                // The view's order, kept while the listing and the view stay the same (sorting
                // 20 000 names is most of a preview's cost; typing in a step changes neither).
                // Keyed by the listing itself (held, compared by pointer): an address alone can
                // be a new listing's once the old one is freed.
                let mut cache: Option<(Arc<Listing>, ViewOpts, Arc<Vec<u32>>)> = None;
                loop {
                    let job = {
                        let mut g = s.job.lock().unwrap();
                        loop {
                            if s.stop.load(Ordering::Relaxed) {
                                return;
                            }
                            if let Some(j) = g.take() {
                                break j;
                            }
                            g = s.ready.wait(g).unwrap();
                        }
                    };
                    let order = match &cache {
                        Some((l, v, o)) if Arc::ptr_eq(l, &job.listing) && *v == job.view => o.clone(),
                        _ => {
                            let o = Arc::new(scan::view(&job.listing, &job.view));
                            cache = Some((job.listing.clone(), job.view.clone(), o.clone()));
                            o
                        }
                    };
                    let seq = job.seq;
                    let cancelled = || s.latest.load(Ordering::Relaxed) != seq || s.stop.load(Ordering::Relaxed);
                    if let Some(p) = compute(&job, &order, &cancelled)
                        && !cancelled()
                    {
                        deliver(p);
                    }
                }
            })
            .expect("preview thread");
        Worker { shared }
    }

    pub fn submit(&self, job: Job) {
        self.shared.latest.store(job.seq, Ordering::Relaxed);
        *self.shared.job.lock().unwrap() = Some(job);
        self.shared.ready.notify_one();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.ready.notify_one();
    }
}
