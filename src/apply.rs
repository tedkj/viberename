//! The renames themselves, the journal, Undo and recovery.
//!
//! Every batch is journaled before its first rename: a JSON file (written whole or not at all)
//! with each item's folder, old and new name and where every item stood when the run began,
//! plus an append-only log with one line per rename done. Together they say where each item is
//! at any moment, so a run cut short (the app killed, the power gone) can be finished or rolled
//! back on the next start, temporary names included. Undo is the same machinery run backwards.
//!
//! A rename never replaces anything (`MoveFileExW` without REPLACE_EXISTING). An item that
//! fails (locked, access denied, its new name taken since the preview) fails alone, and leaves
//! nothing in a temporary name: whatever was parked for it goes back to its old name.

use crate::cli_guard::{self as guard, AtError, OwnFolder, ReadRefusal};
use crate::names::{self, fold};
use crate::fsx::{self, RenameError};
use crate::plan::{self, Move, Plan};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};

// ---------- the moving parts ----------

/// What renames on disk (a fake one in tests, to inject failures anywhere).
pub trait Mover {
    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), RenameError>;
    /// The rename of batch item `item` (its index in the batch's items), the one call the executor
    /// makes: the command line's mover proves by it that the file at `from` is that very item
    /// (src/cli.rs `HandleMover`); every other mover renames by path (`rename`), as the window's
    /// `Disk` always did.
    fn rename_item(&mut self, _item: usize, from: &Path, to: &Path) -> Result<(), RenameError> {
        self.rename(from, to)
    }
    /// Called once per run, after the run's batch is saved and its log is open, right before its
    /// first rename: an Err ends the run there with nothing renamed (the command line's second
    /// look for another batch over the same items, which only a batch on disk makes reliable).
    /// The window's `Disk` has nothing to say.
    fn begin(&mut self) -> Result<(), String> {
        Ok(())
    }
    /// Called once per run before its batch is saved: each batch item's folder as the run finds
    /// it (`dirs_now`), the items, each item's name now, and which items this run moves. The
    /// window's mover holds the folders of the moving items from here (`ByHandle`); an Err ends the
    /// run there with nothing renamed and the batch as it was. The command line's mover holds its
    /// folders from before the run.
    fn start(&mut self, _dirs: &[PathBuf], _items: &[Item], _cur: &[String], _moving: &[usize]) -> Result<(), String> {
        Ok(())
    }
}

/// The window's mover: every rename by handle, relative to a folder held for the
/// whole run, each item proved to be the one the batch records (src/cli.rs `WindowRun`, the command
/// line's `HandleMover` with its folders held by the window's paths). A folder swapped for a link
/// in the middle of a run cannot lead a rename elsewhere.
pub struct ByHandle(crate::cli::WindowRun);

impl ByHandle {
    pub fn new() -> ByHandle {
        ByHandle(crate::cli::WindowRun::new())
    }
}

impl Default for ByHandle {
    fn default() -> ByHandle {
        ByHandle::new()
    }
}

impl Mover for ByHandle {
    /// Never by path: a rename without its item is refused (the executor always names it).
    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), RenameError> {
        self.0.rename_item(usize::MAX, from, to)
    }

    fn rename_item(&mut self, item: usize, from: &Path, to: &Path) -> Result<(), RenameError> {
        // On FAT or exFAT by path, as the window always renamed.
        if self.0.on_fat(from) {
            return fsx::rename(from, to);
        }
        self.0.rename_item(item, from, to)
    }

    fn start(&mut self, dirs: &[PathBuf], items: &[Item], cur: &[String], moving: &[usize]) -> Result<(), String> {
        self.0.hold(dirs, items, cur, moving);
        Ok(())
    }
}

/// Renames by path (tests, and the window before it renamed by handle).
pub struct Disk;

impl Mover for Disk {
    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), RenameError> {
        fsx::rename(from, to)
    }
}

/// Hears every rename done and every item given up on (the journal's log).
pub trait Sink {
    fn moved(&mut self, item: usize, name: &str);
    fn failed(&mut self, item: usize, reason: &str);
    /// False once something could not be recorded: no rename may follow (it would be one
    /// recovery never hears of).
    fn ok(&self) -> bool {
        true
    }
}

/// A sink that forgets (tests of the executor alone).
pub struct NoSink;
impl Sink for NoSink {
    fn moved(&mut self, _: usize, _: &str) {}
    fn failed(&mut self, _: usize, _: &str) {}
}

/// Run `plan` (`ids[k]` being the batch item that the plan's move `k` moves). `cur` holds each
/// batch item's current name and follows every rename. Returns why items failed.
/// `progress(done, total)` after each item.
pub fn execute(
    plan: &Plan,
    ids: &[usize],
    cur: &mut [String],
    mover: &mut dyn Mover,
    sink: &mut dyn Sink,
    progress: &mut dyn FnMut(usize, usize),
) -> HashMap<usize, String> {
    let total = plan.len();
    let mut done = 0;
    let mut failed: HashMap<usize, String> = HashMap::new();
    for g in &plan.groups {
        let mut run = GroupRun { dir: &g.dir, mover: &mut *mover, sink: &mut *sink, cur: &mut *cur, failed: &mut failed, members: Vec::with_capacity(g.items.len()), items: HashMap::with_capacity(g.items.len()) };
        for it in &g.items {
            let b = ids[it.id];
            run.members.push(b);
            run.items.insert(b, it);
        }
        let parked = g.items.iter().filter_map(|it| it.temp.as_deref().map(|t| (ids[it.id], t)));

        // 1. Into the temporary names.
        let mut in_temp: Vec<usize> = Vec::new();
        for (b, t) in parked.clone() {
            if run.park(b, t) {
                in_temp.push(b);
            }
        }
        let parked_ok: HashSet<usize> = in_temp.iter().copied().collect();
        // 2. The direct renames.
        for b in g.items.iter().filter(|it| it.temp.is_none()).map(|it| ids[it.id]) {
            let it = run.items[&b];
            match run.mv(b, &it.from, &it.to) {
                Ok(()) => {}
                Err(e) => run.fail(b, e.reason()),
            }
            done += 1;
            progress(done, total);
        }
        // 3. Out of the temporary names. An item still at its old name (it failed) keeps that
        // name taken, so whoever was to get it goes home instead, and so on down the chain.
        // (A worklist over the names: linear however long the chain.)
        let mut wanting: HashMap<String, Vec<usize>> = HashMap::new();
        for &b in &in_temp {
            wanting.entry(fold(&run.items[&b].to)).or_default().push(b);
        }
        let mut queue: Vec<String> = run.members.iter().filter(|b| run.cur[**b] == run.items[*b].from).map(|b| fold(&run.items[b].from)).collect();
        let mut doomed: Vec<usize> = Vec::new();
        let mut is_doomed: HashSet<usize> = HashSet::new();
        while let Some(name) = queue.pop() {
            for &b in wanting.get(&name).map(|v| v.as_slice()).unwrap_or(&[]) {
                if is_doomed.insert(b) {
                    doomed.push(b);
                    queue.push(fold(&run.items[&b].from));
                }
            }
        }
        for &b in &doomed {
            let reason = format!("its new name {} is still taken by an item that could not be renamed", run.items[&b].to);
            run.fail(b, reason);
            run.go_home(b, &mut HashSet::new());
            done += 1;
            progress(done, total);
        }
        for &b in in_temp.iter().filter(|b| !is_doomed.contains(b)) {
            let now = run.cur[b].clone();
            let it = run.items[&b];
            if let Err(e) = run.mv(b, &now, &it.to) {
                run.fail(b, e.reason());
                run.go_home(b, &mut HashSet::new());
            }
            done += 1;
            progress(done, total);
        }
        // Parked items that never got out of their old name already counted as failed above.
        for (b, _) in parked {
            if !parked_ok.contains(&b) {
                done += 1;
                progress(done, total);
            }
        }
    }
    failed
}

struct GroupRun<'a> {
    dir: &'a Path,
    mover: &'a mut dyn Mover,
    sink: &'a mut dyn Sink,
    cur: &'a mut [String],
    failed: &'a mut HashMap<usize, String>,
    members: Vec<usize>,
    // Undo and recovery can run just part of a batch. Borrow its planned names by batch index.
    items: HashMap<usize, &'a plan::Item>,
}

impl GroupRun<'_> {
    fn mv(&mut self, b: usize, from: &str, to: &str) -> Result<(), RenameError> {
        if !self.sink.ok() {
            return Err(RenameError { code: fsx::NO_JOURNAL });
        }
        self.mover.rename_item(b, &self.dir.join(from), &self.dir.join(to))?;
        self.cur[b] = to.to_string();
        self.sink.moved(b, to);
        Ok(())
    }

    fn fail(&mut self, b: usize, reason: String) {
        self.sink.failed(b, &reason);
        self.failed.entry(b).or_insert(reason);
    }

    /// Names in this folder nobody may be parked in now.
    fn busy(&self) -> HashSet<String> {
        let mut s: HashSet<String> = HashSet::new();
        for b in &self.members {
            s.insert(fold(&self.cur[*b]));
            let it = self.items[b];
            s.insert(fold(&it.from));
            s.insert(fold(&it.to));
        }
        s
    }

    /// Into a temporary name; a name that turned out to be taken is answered with the next one.
    fn park(&mut self, b: usize, first: &str) -> bool {
        let it = self.items[&b];
        let from = it.from.as_str();
        let mut t = std::borrow::Cow::Borrowed(first);
        // Built only if the planned name is taken (it costs a pass over the folder's items).
        let mut tried: Option<HashSet<String>> = None;
        for _ in 0..20 {
            match self.mv(b, from, &t) {
                Ok(()) => return true,
                Err(e) if e.exists() => {
                    let set = tried.get_or_insert_with(|| self.busy());
                    set.insert(fold(&t));
                    t = std::borrow::Cow::Owned(plan::temp_name(from, set, 1));
                }
                Err(e) => {
                    self.fail(b, e.reason());
                    return false;
                }
            }
        }
        self.fail(b, "no free temporary name was found".into());
        false
    }

    /// Back to the old name. If an item of this batch has taken it meanwhile, that one steps
    /// aside first (and goes home too). Whatever cannot go home stays where it is, and the
    /// failure says so.
    fn go_home(&mut self, b: usize, seen: &mut HashSet<usize>) {
        let it = self.items[&b];
        let from = it.from.as_str();
        if self.cur[b] == from {
            return;
        }
        seen.insert(b);
        let now = self.cur[b].clone();
        match self.mv(b, &now, from) {
            Ok(()) => return,
            Err(e) if e.exists() => {
                let occupant = self.members.iter().copied().find(|&k| k != b && !seen.contains(&k) && fold(&self.cur[k]) == fold(from));
                if let Some(k) = occupant {
                    let busy = self.busy();
                    let t = plan::temp_name(&self.items[&k].from, &busy, 1);
                    let kn = self.cur[k].clone();
                    if self.mv(k, &kn, &t).is_ok() {
                        let to_k = &self.items[&k].to;
                        self.fail(k, format!("put back: {from} had to get its old name back, and {to_k} was it"));
                        let now = self.cur[b].clone();
                        if self.mv(b, &now, from).is_ok() {
                            self.go_home(k, seen);
                            return;
                        }
                        self.go_home(k, seen);
                    }
                }
            }
            Err(_) => {}
        }
        let stranded = self.cur[b].clone();
        let r = self.failed.get(&b).cloned().unwrap_or_default();
        self.failed.insert(b, format!("{r}; it could not get its old name back and is now named {stranded}"));
        self.sink.failed(b, &format!("stranded as {stranded}"));
    }
}

// ---------- the journal ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Renaming (unfinished if found on start).
    Running,
    Done,
    /// Undoing (unfinished if found on start).
    Undoing,
    Undone,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// The folder the item was in when the batch was planned.
    pub dir: PathBuf,
    pub from: String,
    pub to: String,
    pub is_dir: bool,
    /// The temporary name it was planned to be parked in, if any (recovery looks there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp: Option<String>,
    /// Its file id (NTFS, ReFS), which recovery finds it by whatever its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u128>,
    /// A recovery gave up on it: Give up for one it could not reach, or one left alone
    /// without a file id ("check it in Explorer"). Its journal word stays the last one known, so
    /// every name it may be under (old, new, temporary, that word) stays on record; it is no
    /// longer this batch's to undo, and an older batch's Undo leaves any of its items alone that
    /// may be under one of those names, as names alone cannot tell them apart. False in journals
    /// written before it was kept.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub given_up: bool,
    /// Where it has no file id (FAT, exFAT, a share that gives none): what it was when it was
    /// renamed, so Undo and recovery never take another file at its name for it.
    /// None in journals written before it was kept (those go by name and kind, as they did).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp: Option<Stamp>,
}

/// An item without a file id as it was renamed: a file's size and last write, a folder's
/// creation time (FILETIME ticks; 0 where the drive keeps none). A rename changes none of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub modified: u64,
    #[serde(default)]
    pub created: u64,
}

impl Stamp {
    /// Of an entry as Windows lists it.
    pub fn of(f: &fsx::Found) -> Stamp {
        Stamp { size: if f.is_dir() { 0 } else { f.size }, modified: f.modified, created: f.created }
    }

    /// Whether what is at the item's name now (`is_dir`, `size`, `modified`, `created`) may be the
    /// item: a file by its size and last write; a folder by its creation time where both are
    /// known, else by its kind alone (the caller checks the kind).
    pub fn fits(&self, is_dir: bool, size: u64, modified: u64, created: u64) -> bool {
        if is_dir {
            self.created == 0 || created == 0 || same_time(self.created, created)
        } else {
            self.size == size && same_time(self.modified, modified)
        }
    }
}

/// The same time, or one a whole number of quarter hours away, up to 26 hours: FAT keeps local
/// time, which Windows reads with the offset in force now, so after a clock change (summer time,
/// another time zone) every time on a FAT drive reads that much off.
fn same_time(a: u64, b: u64) -> bool {
    const QUARTER: u64 = 15 * 60 * 10_000_000;
    let d = a.abs_diff(b);
    d.is_multiple_of(QUARTER) && d <= 26 * 4 * QUARTER
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Batch {
    pub id: String,
    /// Unix seconds.
    pub time: u64,
    /// What History shows as the place.
    pub folder: String,
    pub state: State,
    pub items: Vec<Item>,
    /// Each item's name when the current run (rename, undo, recovery) began; the log replays
    /// from here.
    pub at: Vec<String>,
    /// Why items failed in the rename (empty for the ones that went through).
    #[serde(default)]
    pub failed: HashMap<usize, String>,
    /// Which items the rename gave their new name (what Undo takes back).
    #[serde(default)]
    pub done: Vec<bool>,
    /// When the computer running it last started (unix seconds, `boot_time`): a recovery in
    /// the same session can take the log at its word (only a power cut or a reboot loses log
    /// lines or renames). 0 in journals written before this was kept: another session.
    #[serde(default)]
    pub boot: u64,
    /// The folders the batch renamed in, one per volume: each the deepest folder all of that
    /// volume's item folders are in, with what it was then. Every item's folder lies
    /// under one of them (`sound`), and Undo and recovery change nothing when one is not the
    /// same folder now. Empty in journals written before these were kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roots: Vec<Root>,
    /// An Undo undid some of its items and left others it could not reach or look at, still to
    /// undo: History says "Partly undone" (no longer read from the items' shape, which a
    /// recovery writes too). Read only on a batch that is Done: an Undone one with it set is one
    /// an older build left so, fully undone. False in journals written before it was kept.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partly: bool,
    /// Some of its items were given up on (`Item::given_up`): History says how many, and
    /// their last known names. Its own flag, so an older build's Undone + `partly` is never read
    /// as one. False in journals written before it was kept.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub given_up: bool,
    /// A recovery kept it unfinished for items it could not reach: what it waits for, which the
    /// next start's question says, with a way to give up on them. None otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<Waiting>,
    /// For a batch the command line wrote: each of its folders it reached through a junction, as
    /// walked (`dir`, what the items record) and as the person typed it (`typed`), so the window's
    /// text check of which batches touch which items (`touched`) also matches the spelling the
    /// person used. Empty otherwise; readers before it was kept ignore it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spellings: Vec<Spelling>,
}

/// A folder of a batch in two spellings (`Batch::spellings`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spelling {
    pub dir: PathBuf,
    pub typed: PathBuf,
}

/// Why an item was not reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reach {
    /// Its folder does not answer (a drive unplugged, a share down).
    Away,
    /// Another drive or share at its letter now (another volume serial).
    Other,
    /// The folder the batch renamed in is not that folder now (replaced, moved).
    Changed,
}

/// What a recovery kept unfinished waits for: the first item it could not reach (why, and the
/// folder or drive by name), how many it could not reach, and which: Give up gives up on those
/// only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    pub why: Reach,
    pub at: String,
    pub n: usize,
    /// The items it could not reach. Empty in journals written before they were kept: Give up
    /// then goes by `n`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<usize>,
}

/// A folder a batch renamed in (`Batch::roots`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Root {
    pub dir: PathBuf,
    /// Its volume serial and file id when the batch began (`fsx::identity`; None where the
    /// volume keeps no stable ids).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<(u64, u128)>,
    /// The serial of the volume it was on (`fsx::volume_serial`), kept where there is no file id
    /// too (FAT, exFAT): another drive or share at the same letter is not where its items are.
    /// None in journals written before it was kept, and where the volume gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<u32>,
}

impl Batch {
    /// Items that have their new name (now, by the journal).
    pub fn renamed(&self) -> usize {
        self.items.iter().zip(&self.at).filter(|(i, a)| i.from != i.to && **a == i.to).count()
    }

    pub fn unfinished(&self) -> bool {
        matches!(self.state, State::Running | State::Undoing)
    }

    /// Is item `i` still this batch's to undo, by the journal: off its old name and not given up
    /// on.
    fn to_undo(&self, i: usize) -> bool {
        self.at[i] != self.items[i].from && !self.items[i].given_up
    }

    /// How many of its items were given up on.
    pub fn given_up_count(&self) -> usize {
        self.items.iter().filter(|it| it.given_up).count()
    }
}

pub struct Journal {
    dir: PathBuf,
    store: Store,
    /// How a batch is put in canonical form before overlaps between batches are judged (`touches`
    /// callers, `blocked`): None (the window) compares the batches' own text; the command line gives
    /// its walk (every folder resolved to the path the walk reaches, a junction onto a local drive
    /// judged by its target), and None from it means "cannot be told" (counted as overlapping).
    canon: Option<Canon>,
    /// How a portable copy's window opens the journal's files by path (`as_itself`): each as itself,
    /// a link at one of their names counting as not there, so nothing is read through a link anyone
    /// holding the stick can plant. None (an installed copy) opens them by path as 0.2.5 did.
    links: Option<crate::fsx::LinkJudge>,
}

/// Folders already put in canonical form during one judgement (`plan::key` of the folder as a
/// batch names it), shared by every batch that judgement looks at: each folder is walked once.
pub type CanonCache = HashMap<String, Option<PathBuf>>;

/// How a batch is put in canonical form (`Journal::with_canon`), through a judgement's cache.
pub type Canon = fn(&Batch, &mut CanonCache) -> Option<Batch>;

/// How a journal's files are reached.
enum Store {
    /// By their paths in `dir` (the window; a portable copy's reads them as themselves:
    /// `Journal::as_itself`).
    Path,
    /// Through the journal folder held as itself (`cli_guard::own_folder`: walked from the drive
    /// down, no link taken from the app's data folder on, held so it cannot be swapped): every
    /// file is made, written, read, deleted and locked by the folder's handle, opened as itself,
    /// so a link planted in the folder is refused, never followed (the command line's journal).
    /// The window's log of a run and its claim file are never
    /// opened to tell whether a run is going: a claim is seen in a folder listing.
    Held(OwnFolder),
    /// The journal folder is not there, and the reader does not make it: it holds nothing.
    Absent,
}

/// Batches kept for History and Undo.
pub const KEEP: usize = 20;

/// How many times a run's log open is asked again past a probe's sharing violation (`open_log`,
/// 20 ms apart).
const LOG_TRIES: u32 = 10;

/// The most of one batch file, or of one run's log, read through a held journal folder (the
/// scanner's item limit at 4 KiB an item; the window reads its own uncapped).
const JOURNAL_CAP: u64 = crate::scan::MAX_ITEMS as u64 * 4096;

/// The most entries a held journal folder's listing reads (it keeps 20 batches and the unfinished
/// ones, with their logs and claims).
const JOURNAL_LIST: usize = 100_000;

/// A held operation's refusal as an I/O error (Windows' own error as it is, else the guard's word).
fn at_io(e: AtError) -> std::io::Error {
    match e {
        AtError::Io(e) => e,
        other => std::io::Error::other(other.word()),
    }
}

/// FILE_FLAG_OPEN_REPARSE_POINT: a link at the name is opened as itself, never followed.
const OPEN_AS_ITSELF: u32 = 0x0020_0000;

/// An open file that is a reparse point (a link planted at one of the journal's names).
fn is_reparse(f: &std::fs::File) -> bool {
    use std::os::windows::fs::MetadataExt;
    f.metadata().is_ok_and(|m| m.file_attributes() & 0x400 != 0)
}

/// The journal folder is not there (a reader's journal, `Store::Absent`).
fn absent() -> std::io::Error {
    std::io::Error::from(std::io::ErrorKind::NotFound)
}

impl Journal {
    pub fn new(dir: PathBuf) -> Journal {
        Journal { dir, store: Store::Path, canon: None, links: None }
    }

    /// This journal with its files opened as themselves when `on` (a portable copy's window): a
    /// batch file that is a link counts as damaged, a log or claim file that is one as not there.
    pub fn as_itself(mut self, on: bool) -> Journal {
        self.links = on.then_some(crate::fsx::is_link as crate::fsx::LinkJudge);
        self
    }

    /// Whether this journal's files are opened as themselves (`as_itself`).
    pub fn reads_as_itself(&self) -> bool {
        self.links.is_some()
    }

    /// One of the journal's files read whole by its path: as 0.2.5 did, or as itself (`as_itself`).
    fn read_path(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        match self.links {
            None => std::fs::read(path),
            Some(link) => crate::fsx::read_as_itself(path, link),
        }
    }

    /// The journal in the folder held as itself (`cli_guard::own_folder` of the app's data folder
    /// and `journal`), or, with None, a journal folder that is not there (nothing in it; nothing
    /// can be written to it). `dir` is the folder's path, for messages only.
    pub fn held(dir: PathBuf, folder: Option<OwnFolder>) -> Journal {
        Journal { dir, store: folder.map_or(Store::Absent, Store::Held), canon: None, links: None }
    }

    /// This journal with batches judged in canonical form for overlaps (`canon`).
    pub fn with_canon(mut self, canon: Canon) -> Journal {
        self.canon = Some(canon);
        self
    }

    /// Batch `b` as overlaps are judged on this journal: itself (the window), or its canonical form
    /// (`with_canon`); None when that cannot be told.
    pub fn canonical<'b>(&self, b: &'b Batch) -> Option<std::borrow::Cow<'b, Batch>> {
        self.canonical_with(b, &mut CanonCache::new())
    }

    /// `canonical` through a judgement's cache (one walk per folder for all its batches).
    pub fn canonical_with<'b>(&self, b: &'b Batch, cache: &mut CanonCache) -> Option<std::borrow::Cow<'b, Batch>> {
        match self.canon {
            None => Some(std::borrow::Cow::Borrowed(b)),
            Some(f) => f(b, cache).map(std::borrow::Cow::Owned),
        }
    }

    /// The journal folder there to write in: made by path (the window), held already (`held`).
    fn ready(&self) -> std::io::Result<()> {
        match &self.store {
            Store::Path => std::fs::create_dir_all(&self.dir),
            Store::Held(_) => Ok(()),
            Store::Absent => Err(absent()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn json(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn log_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.log"))
    }

    /// Whole or not at all, flushed to disk before it counts.
    pub fn save(&self, b: &Batch) -> std::io::Result<()> {
        let body = serde_json::to_vec(b).map_err(std::io::Error::other)?;
        match &self.store {
            // The same body under the same name, written whole by the held folder's writer (a
            // temporary file made by the folder's handle, moved onto the name by it).
            Store::Held(o) => return write_held(o, &format!("{}.json", b.id), &body, true).map_err(at_io),
            Store::Absent => return Err(absent()),
            Store::Path => {}
        }
        std::fs::create_dir_all(&self.dir)?;
        let path = self.json(&b.id);
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let r = (|| {
            // Made new as itself: anything left at the temporary name goes first
            // (a link there is removed itself, never followed), and a link planted again in that
            // instant makes the save fail; nothing is ever written through one.
            use std::os::windows::fs::OpenOptionsExt;
            let _ = std::fs::remove_file(&tmp);
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).custom_flags(OPEN_AS_ITSELF).open(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &path)
        })();
        if r.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        r
    }

    /// Does the journal hold batch `id`, in any state (its file, readable or not)? A batch that
    /// renamed nothing is removed (`rename`), so false means it never renamed anything.
    pub fn holds(&self, id: &str) -> bool {
        match &self.store {
            Store::Path => self.json(id).exists(),
            // Looked at as itself: anything there but "nothing" counts (a file that cannot be
            // read is held, as `exists` holds one).
            Store::Held(o) => !matches!(guard::stat_at(o.held(), OsStr::new(&format!("{id}.json"))), Err(AtError::Missing)),
            Store::Absent => false,
        }
    }

    /// The batch `id`, when it reads and is one the app could have written (`sound`): anything
    /// else is damaged, counted as such and never run.
    pub fn load(&self, id: &str) -> Option<Batch> {
        let bytes = match &self.store {
            Store::Path => self.read_path(&self.json(id)).ok()?,
            // A regular file opened as itself by the folder's handle (a link there is not read),
            // at most JOURNAL_CAP bytes.
            Store::Held(o) => o.read_capped(&format!("{id}.json"), JOURNAL_CAP).ok()?,
            Store::Absent => return None,
        };
        let b: Batch = serde_json::from_slice(&bytes).ok()?;
        sound(&b, id).then_some(b)
    }

    /// A fresh log for a run of `b` (an old one goes: `b.at` already holds what it said). It
    /// stays open, readable but not writable by anyone else, while the run lasts: that is how
    /// another VibeRename tells a batch being run from one left unfinished.
    ///
    /// A sharing violation (32) is asked again a few times, 20 ms apart: it is another process's
    /// `log_held` probe, which opens the log for writing for an instant. `live` asks the claim
    /// first, but a check that found no claim a moment before this run took it can still be
    /// about to probe the log when the run gets here (a checker thread descheduled between its
    /// two looks: the flake of `checks_from_other_handles_never_fail_a_run_or_a_claim`). The run
    /// holds the claim, so no other run can hold the log; the probe's handle is gone at once.
    ///
    /// Through a held folder (`held`) the old log is deleted by the folder's handle and the new one
    /// made by it, never opened by name: a link planted at `<id>.log` is refused (`link`), never
    /// truncated through. Made with no sharing at all.
    fn open_log(&self, b: &Batch) -> std::io::Result<Log> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        match &self.store {
            Store::Held(o) => return held_log(o, &b.id),
            Store::Absent => return Err(absent()),
            Store::Path => {}
        }
        // Opened as itself: a link planted at the log's name is never truncated
        // through; it is removed itself and the log made again, once.
        let open = || std::fs::OpenOptions::new().create(true).write(true).truncate(true).share_mode(FILE_SHARE_READ).custom_flags(OPEN_AS_ITSELF).open(self.log_path(&b.id));
        let mut tries = 0;
        let mut relinked = false;
        let file = loop {
            match open() {
                Err(e) if e.raw_os_error() == Some(32) && tries < LOG_TRIES => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Ok(f) if is_reparse(&f) => {
                    drop(f);
                    if relinked {
                        return Err(std::io::Error::other("a link is in the way of the journal's log"));
                    }
                    relinked = true;
                    let _ = std::fs::remove_file(self.log_path(&b.id));
                }
                r => break r?,
            }
        };
        Ok(Log::on(Box::new(file)))
    }

    /// Is `id` being run right now (by this or another process): its log held open by a run, or
    /// the batch claimed (`claim`) by a rename, an undo or a recovery?
    pub fn live(&self, id: &str) -> bool {
        // The claim first: it is held from before a run's batch is saved, so a
        // check never opens the log of a batch being run, which in the instant between the
        // batch's save and the log's open would make that run fail on the log.
        self.claimed(id) || self.log_held(id)
    }

    /// Is `id`'s log held open by a run right now? Through a held folder never asked (false): that
    /// look opens the log for writing, in the way of a window run about to open it;
    /// the claim (`claimed`) tells a run of this build, and only a run of a build from
    /// before claims holds its log without one.
    pub fn log_held(&self, id: &str) -> bool {
        if !matches!(self.store, Store::Path) {
            return false;
        }
        // As itself (`as_itself`): the access std's append asks for, so the probe is refused by a
        // run's log exactly as before.
        const APPEND: u32 = windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_WRITE & !windows_sys::Win32::Storage::FileSystem::FILE_WRITE_DATA;
        let open = match self.links {
            None => std::fs::OpenOptions::new().append(true).open(self.log_path(id)),
            Some(link) => crate::fsx::open_as_itself(&self.log_path(id), APPEND, link),
        };
        match open {
            Ok(_) => false,
            Err(e) => e.raw_os_error() == Some(32), // ERROR_SHARING_VIOLATION
        }
    }

    /// Batch `id`'s claim file (`claim`): `<journal>\<id>.run`.
    pub fn run_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.run"))
    }

    /// Take batch `id` for this process (the per-batch claim): its `<id>.run` file opened
    /// with no sharing and deleted by the system when the handle closes, however the process ends
    /// (a kill too, so a dead claimer never blocks). Taken BEFORE the batch is read, by a rename,
    /// an undo and a recovery alike, so two processes never both rewrite one batch (a second
    /// recoverer used to save its own view of the batch, then fail on the log and say "nothing
    /// was changed").
    ///
    /// A sharing violation (32) is another process's claim, or a check (`claimed`) opening it this
    /// instant; "access denied" (5) is a claim let go this instant, still being deleted. Both are
    /// asked again a few times, 20 ms apart, before 32 is `Busy`. A 5 that stays is
    /// looked at: a read-only file there is made writable, an empty folder there is
    /// removed, once, and the claim tried again; what is still in the way is `Blocked`.
    ///
    /// Through a held folder (`held`) the claim is the guard's lock file (`OwnFolder::lock`): made
    /// or opened as itself by the folder's handle, then held with no sharing and delete-on-close on
    /// that same handle, so a link planted at `<id>.run` is never followed and its target never
    /// deleted (as a plain open with delete-on-close would). The window's claim and this one shut
    /// each other out alike (no sharing on either). A folder, a link or a hard link there is
    /// `Blocked` (nothing is cleared through a held folder); a read-only file there is the guard's
    /// to make writable, once.
    pub fn claim(&self, id: &str) -> Result<Claim, ClaimError> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const WRITE_AND_DELETE: u32 = 0x4001_0000; // GENERIC_WRITE | DELETE
        let path = self.run_path(id);
        match &self.store {
            Store::Held(o) => return held_claim(o, id, &path),
            Store::Absent => return Err(ClaimError::Io(absent())),
            Store::Path => {}
        }
        // Opened as itself: a link planted at the claim's name is the one thing
        // deleted when the handle closes, never what it leads to; it goes at once and the claim is
        // made again, once.
        let open = || std::fs::OpenOptions::new().write(true).access_mode(WRITE_AND_DELETE).create(true).truncate(false).share_mode(0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE | OPEN_AS_ITSELF).open(&path);
        let mut tries = 0;
        let mut cleared = false;
        let mut relinked = false;
        loop {
            match open() {
                Ok(f) if is_reparse(&f) => {
                    drop(f);
                    if relinked {
                        return Err(ClaimError::Linked(path.clone()));
                    }
                    relinked = true;
                }
                Ok(f) => return Ok(Claim(Hold::File(f))),
                Err(e) if matches!(e.raw_os_error(), Some(5 | 32)) && tries < 5 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) if e.raw_os_error() == Some(32) => return Err(ClaimError::Busy),
                Err(e) if e.raw_os_error() == Some(5) => {
                    // Something made by someone else: clear it once (a read-only file, an empty
                    // folder), then try again.
                    let what = std::fs::symlink_metadata(&path);
                    let blocking = what.as_ref().is_ok_and(|m| m.is_dir() || m.permissions().readonly());
                    if !blocking {
                        return Err(ClaimError::Io(e));
                    }
                    if cleared {
                        return Err(ClaimError::Blocked(path.clone()));
                    }
                    cleared = true;
                    let _ = match what {
                        Ok(m) if m.is_dir() => std::fs::remove_dir(&path),
                        Ok(m) => {
                            let mut p = m.permissions();
                            #[allow(clippy::permissions_set_readonly_false)]
                            p.set_readonly(false);
                            std::fs::set_permissions(&path, p)
                        }
                        Err(_) => Ok(()),
                    };
                    tries = 4; // one more try
                }
                Err(e) => return Err(ClaimError::Io(e)),
            }
        }
    }

    /// Is batch `id` claimed by a process right now (`claim`)? A read open fails with a sharing
    /// violation exactly while a claim holds the file; one not there, or being deleted, is free.
    ///
    /// Through a held folder (`held`) the claim file is never opened (a handle on it, even for an
    /// instant, is in the way of a window run taking its claim): it is looked
    /// for in a folder listing (`claim_seen`), and anything but "no claim file" counts as claimed
    /// (busy, never a guess that nothing runs). What a listing says is for showing and for
    /// waiting only: the claim itself (`claim`, an exclusive open) is the lock, and the command
    /// line's `undo` and `recover` leave the deciding to it.
    pub fn claimed(&self, id: &str) -> bool {
        match &self.store {
            Store::Path => {}
            Store::Held(_) | Store::Absent => return self.claim_seen(id) != Some(false),
        }
        let open = match self.links {
            None => std::fs::OpenOptions::new().read(true).open(self.run_path(id)),
            // A link at the claim's name counts as no claim: `claim` itself removes it.
            Some(link) => crate::fsx::open_as_itself(&self.run_path(id), windows_sys::Win32::Foundation::GENERIC_READ, link),
        };
        match open {
            Ok(_) => false,
            Err(e) => e.raw_os_error() == Some(32),
        }
    }

    /// Whether a run's claim on batch `id` is seen (for showing it: `history`'s `going`): by a
    /// look by path (the window's), or through a held folder by a listing, never opening the claim
    /// file: Some(false) when there is none; Some(true) when there is a plain file of that name
    /// last written since this computer started (a claim file is deleted when its holder's handle
    /// closes, however the process ends); None (not known) when the listing cannot be read, or
    /// the name holds something else, or a file from before this computer started (a power cut's
    /// leftover, most likely, but a clock step can make a live claim look so too).
    pub fn claim_seen(&self, id: &str) -> Option<bool> {
        match &self.store {
            Store::Path => Some(self.claimed(id)),
            Store::Held(o) => {
                let name = format!("{id}.run");
                let l = o.list(JOURNAL_LIST).ok()?;
                let Some(e) = l.entries.iter().find(|e| e.name == *name) else { return Some(false) };
                let boot = boot_time();
                let since_boot = e.modified.and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).is_some_and(|d| d.as_secs() + 10 >= boot);
                (e.is_plain_file() && since_boot).then_some(true)
            }
            Store::Absent => Some(false),
        }
    }

    /// The log as text, lossily (a power cut can cut a character in two: the half line is
    /// ignored, the whole lines before it are not). "" when there is none; None when it is
    /// there but cannot be read.
    fn read_log(&self, id: &str) -> Option<String> {
        let read = match &self.store {
            Store::Path => self.read_path(&self.log_path(id)).map_err(|e| e.kind() == std::io::ErrorKind::NotFound),
            // Opened as itself by the folder's handle (a link there is not read), capped.
            Store::Held(o) => o.read_capped(&format!("{id}.log"), JOURNAL_CAP).map_err(|e| matches!(e, ReadRefusal::Missing)),
            Store::Absent => Err(true),
        };
        match read {
            Ok(b) => Some(String::from_utf8_lossy(&b).into_owned()),
            Err(true) => Some(String::new()),
            Err(false) => None,
        }
    }

    /// One of the batch's files deleted (errors left alone, as the window's `remove_file`s): by
    /// path, or by the held folder's handle (a link there is never deleted through: `delete_at`
    /// refuses one).
    fn delete(&self, name: &str) {
        match &self.store {
            Store::Path => {
                let _ = std::fs::remove_file(self.dir.join(name));
            }
            Store::Held(o) => {
                let _ = guard::delete_at(o.held(), OsStr::new(name));
            }
            Store::Absent => {}
        }
    }

    fn drop_log(&self, id: &str) {
        self.delete(&format!("{id}.log"));
    }

    /// The batch's files: its log, its file, and a claim file left behind (a claim that is held
    /// refuses the delete, harmlessly: its holder's handle removes it when it closes).
    pub fn remove(&self, id: &str) {
        self.drop_log(id);
        self.delete(&format!("{id}.json"));
        self.delete(&format!("{id}.run"));
    }

    /// Every batch on disk, newest first (ids sort by time).
    pub fn all(&self) -> Vec<Batch> {
        self.read_all().unwrap_or_default().0
    }

    /// Every batch on disk that reads, newest first, and how many cannot be read now or are
    /// garbled. Those are left exactly as they are (never written over, never pruned); start
    /// tells the user. One pass over the files. A folder that is not there holds none; one that
    /// cannot be listed is an error.
    pub fn read_all(&self) -> std::io::Result<(Vec<Batch>, usize)> {
        let names: Vec<std::ffi::OsString> = match &self.store {
            Store::Path => {
                let rd = match std::fs::read_dir(&self.dir) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
                    r => r?,
                };
                rd.filter_map(|e| e.ok()).map(|e| e.file_name()).collect()
            }
            // The held folder's own listing, by its handle.
            Store::Held(o) => o.list(JOURNAL_LIST).map_err(at_io)?.entries.into_iter().map(|e| e.name).collect(),
            Store::Absent => return Ok((Vec::new(), 0)),
        };
        let mut ids: Vec<String> = names.iter().filter_map(|n| n.to_str().and_then(|n| n.strip_suffix(".json")).map(String::from)).collect();
        ids.sort();
        ids.reverse();
        let mut damaged = 0;
        let all = ids
            .iter()
            .filter_map(|id| {
                let b = self.load(id);
                damaged += b.is_none() as usize;
                b
            })
            .collect();
        Ok((all, damaged))
    }

    /// What start needs, from one read of the journal: the batches cut short (`unfinished`) and
    /// how many batches cannot be read.
    pub fn at_start(&self) -> (Vec<Batch>, usize) {
        let (all, damaged) = self.read_all().unwrap_or_default();
        (self.cut_short(all), damaged)
    }

    pub fn history(&self) -> Vec<Batch> {
        self.all().into_iter().filter(|b| !b.unfinished()).collect()
    }

    /// Batches cut short (not the ones another VibeRename is running right now), oldest first.
    pub fn unfinished(&self) -> Vec<Batch> {
        self.cut_short(self.all())
    }

    fn cut_short(&self, all: Vec<Batch>) -> Vec<Batch> {
        let mut v: Vec<Batch> = all.into_iter().filter(|b| b.unfinished() && !self.live(&b.id)).collect();
        v.reverse(); // oldest first
        v
    }

    /// Keep the newest `KEEP` finished batches (and every unfinished one).
    pub fn prune(&self) {
        for b in self.history().into_iter().skip(KEEP) {
            self.remove(&b.id);
        }
    }

    /// Where each item is by the journal: `at`, then the log. A last line cut short is ignored.
    pub fn replay(&self, b: &Batch) -> (Vec<String>, HashMap<usize, String>) {
        replay(&b.at, &self.read_log(&b.id).unwrap_or_default())
    }
}

/// A batch held by this process (`Journal::claim`) while the handle lives.
pub struct Claim(#[allow(dead_code)] Hold);

/// What holds a claim: the window's file opened by path, or the guard's lock in a held folder.
#[allow(dead_code)]
enum Hold {
    File(std::fs::File),
    Lock(guard::Lock),
}

/// One of the app's own files written whole through its held folder (`OwnFolder::write`), asked
/// again a few times, 20 ms apart, while another process holds the old file this instant without
/// delete sharing (a scanner looking at a file just written): only then `Busy`. Also the command
/// line's plan marks (src/cli.rs).
pub fn write_held(o: &OwnFolder, name: &str, body: &[u8], replace: bool) -> Result<(), AtError> {
    let mut tries = 0;
    loop {
        match o.write(name, body, replace) {
            Err(AtError::Busy) if tries < LOG_TRIES => {}
            r => return r,
        }
        tries += 1;
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// `Journal::claim` through a held folder: the guard's lock file, asked again a few times while
/// another process holds it this instant (a window's `claimed` look, a claim being let go) before
/// it is `Busy`, as the window's claim does.
fn held_claim(o: &OwnFolder, id: &str, path: &Path) -> Result<Claim, ClaimError> {
    let name = format!("{id}.run");
    let mut tries = 0;
    loop {
        match o.lock(&name) {
            Ok(l) => return Ok(Claim(Hold::Lock(l))),
            Err(AtError::Busy) if tries < 5 => {}
            Err(AtError::Io(e)) if e.raw_os_error() == Some(5) && tries < 5 => {}
            Err(AtError::Busy) => return Err(ClaimError::Busy),
            // Something VibeRename did not make: a link (told apart by a look at it as itself: a
            // junction answers "a folder" to the lock's open), a folder, a hard link. Never
            // cleared through a held folder.
            Err(AtError::NotAFile | AtError::Link | AtError::NotAFolder) => {
                let link = guard::stat_at(o.held(), OsStr::new(&name)).is_ok_and(|e| e.is_link());
                return Err(if link { ClaimError::Linked(path.to_path_buf()) } else { ClaimError::Blocked(path.to_path_buf()) });
            }
            Err(e) => return Err(ClaimError::Io(at_io(e))),
        }
        tries += 1;
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A run's log made new inside the held journal folder, by the folder's handle (`NtCreateFile`
/// with the folder as RootDirectory: never by path, nothing followed: FILE_CREATE never opens
/// anything that is there, a link included), for WRITING ONLY, shared for READING ONLY, exactly as
/// the window's log is (`open_log`: FILE_SHARE_READ): while a run goes, its log can be read
/// (History, `history <id>`, a recovery's look, a person's `Get-Content` or editor) but not
/// written, and the window's `log_held` look still sees it held. The name is judged by the caller
/// (`held_log`: `check_new_name`). The app's own, a kit wish: the guard's `create_shared_at` also
/// asks for DELETE and read-attributes access, so a reader that does not share deleting (most
/// readers but Rust's std and the guard) is refused while a run holds the log (measured on
/// 2026-11-30); a `create_shared_at` without DELETE access would replace this.
fn create_log_at(folder: &guard::Held, name: &OsStr) -> Result<std::fs::File, AtError> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile};
    use windows_sys::Win32::Foundation::{GENERIC_WRITE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, UNICODE_STRING};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, SYNCHRONIZE};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    let units: Vec<u16> = name.encode_wide().collect();
    let bytes = (units.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: units.as_ptr() as *mut u16 };
    let oa = OBJECT_ATTRIBUTES { Length: size_of::<OBJECT_ATTRIBUTES>() as u32, RootDirectory: folder.as_raw_handle(), ObjectName: &us, Attributes: OBJ_CASE_INSENSITIVE, SecurityDescriptor: std::ptr::null(), SecurityQualityOfService: std::ptr::null() };
    // SAFETY: plain data, filled by the call.
    let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut h: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
    // SAFETY: the name, the attributes and the held folder's handle live across the call; the new
    // handle is owned by the File made from it below.
    let status = unsafe {
        NtCreateFile(&mut h, GENERIC_WRITE | SYNCHRONIZE, &oa, &mut io, std::ptr::null(), FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_CREATE, FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT, std::ptr::null(), 0)
    };
    if status < 0 {
        const COLLISION: i32 = 0xC000_0035_u32 as i32;
        const SHARING: i32 = 0xC000_0043_u32 as i32;
        return Err(match status {
            COLLISION => AtError::Exists,
            SHARING => AtError::Busy,
            // SAFETY: a plain conversion of a status code.
            s => AtError::Io(std::io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(s) } as i32)),
        });
    }
    // SAFETY: a handle just made, owned by nothing else.
    Ok(unsafe { std::fs::File::from_raw_handle(h as _) })
}

/// `Journal::open_log` through a held folder: the old log deleted by the folder's handle (a link
/// there refused), the new one made new by it (`create_log_at`: never replacing, written only,
/// shared for reading as the window's log is), asked again a few times while another process has
/// the old one open this instant. The name is judged first, before anything of that name is
/// deleted, by the guard's own rule for a new name (`check_new_name`: no separator, stream, odd,
/// device or shell-file name).
fn held_log(o: &OwnFolder, id: &str) -> std::io::Result<Log> {
    let name = std::ffi::OsString::from(format!("{id}.log"));
    guard::check_new_name(&name).map_err(|_| at_io(AtError::Name))?;
    let mut tries = 0;
    loop {
        let made = match guard::delete_at(o.held(), &name) {
            Ok(()) | Err(AtError::Missing) => create_log_at(o.held(), &name),
            Err(e) => Err(e),
        };
        match made {
            Ok(f) => return Ok(Log::on(Box::new(f))),
            // Held by another this instant, or deleted but not gone yet (a handle still open on it).
            Err(AtError::Busy | AtError::Exists) if tries < LOG_TRIES => {}
            Err(AtError::Io(e)) if e.raw_os_error() == Some(5) && tries < LOG_TRIES => {}
            Err(e) => return Err(at_io(e)),
        }
        tries += 1;
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Why a batch could not be claimed (`Journal::claim`).
#[derive(Debug)]
pub enum ClaimError {
    /// Another process holds it.
    Busy,
    /// Something VibeRename did not make is at the claim file's path and could not be cleared (a
    /// folder with something in it, a read-only file that stays so): that path.
    Blocked(PathBuf),
    /// A link (a symbolic link, a junction) is at the claim file's path, in a held journal folder:
    /// never followed, never cleared: that path.
    Linked(PathBuf),
    Io(std::io::Error),
}

/// The start of the engine's sentence when a link is at a batch's claim file (`ClaimError::
/// Linked`, a held journal folder only): the command line tells it by this.
pub const CLAIM_LINKED: &str = "A link is in the way of this rename's journal";

/// The start of the engine's sentence when a batch's claim file is in the way (`ClaimError::
/// Blocked`): the command line tells it by this, the window shows the sentence.
pub const CLAIM_BLOCKED: &str = "Something is in the way of this rename's journal";

/// The claim on batch `id`, or why not, in the engine's words: `busy` when another process holds
/// it, `gone` when the journal does not hold the batch, the file in the way by name, else
/// `nothing` and the error.
fn take(j: &Journal, id: &str, busy: &str, gone: &str, nothing: &str) -> Result<Claim, String> {
    j.claim(id).map_err(|e| match e {
        ClaimError::Busy => busy.to_string(),
        ClaimError::Blocked(p) => format!("{CLAIM_BLOCKED}: {} is a folder or a read-only file that VibeRename did not make, so nothing was changed. Remove it, then try again", p.display()),
        ClaimError::Linked(p) => format!("{CLAIM_LINKED}: {} is a link, which VibeRename never follows, so nothing was changed", p.display()),
        ClaimError::Io(_) if !j.holds(id) => gone.to_string(),
        ClaimError::Io(e) => format!("{nothing}: the journal could not be written ({e})"),
    })
}

pub struct Log {
    file: Box<dyn Write + Send>,
    /// A line could not be written (the disk full): the run stops there.
    broken: bool,
}

impl Log {
    /// A log on any writer (tests inject failing ones).
    pub fn on(file: Box<dyn Write + Send>) -> Log {
        Log { file, broken: false }
    }

    fn line(&mut self, text: String) {
        if !self.broken && self.file.write_all(text.as_bytes()).is_err() {
            self.broken = true;
        }
    }
}

impl Sink for Log {
    // Plain writes (no flush to the platter per line): what the process wrote survives the
    // process; after a power cut, recovery checks the disk where the log is unsure. A write
    // that fails stops the run: recovery in the same session takes the log as complete.
    fn moved(&mut self, item: usize, name: &str) {
        self.line(format!("m\t{item}\t{name}\n"));
    }
    fn failed(&mut self, item: usize, reason: &str) {
        self.line(format!("f\t{item}\t{}\n", reason.replace(['\t', '\n', '\r'], " ")));
    }
    fn ok(&self) -> bool {
        !self.broken
    }
}

/// A name the journal may hold for an item: one name in its folder, never a path. Names that
/// Windows' plain paths cannot reach (`x.`, `y `, `aux.c`) are listed and renamed like any other,
/// so an old name may be one of those; one with a separator, a drive or stream colon, a control
/// character, `.`, `..` or nothing at all is no name.
pub fn journal_name(n: &str) -> bool {
    use crate::names::Problem;
    n != "." && n != ".." && matches!(names::name_problem(n), None | Some(Problem::TrailingDot | Problem::TrailingSpace | Problem::Reserved(_)))
}

/// A batch from the journal that the app could have written: the id of its file, one `at` (and
/// one `done`, when kept) per item, failures only of items it has, every folder a full path
/// without `.` or `..`, every name one name (`journal_name`; a new or temporary name passes
/// `name_problem` itself, as it did when planned). Anything else is damaged: shown as such and
/// never run (a length that does not match would panic).
///
/// Every item's folder lies under one of the batch's `roots` (at most one per volume), or, in a
/// journal from before roots were kept, under the one folder its place names (`labelled_dir`:
/// the folder picked, or the one items were dropped from): a tampered item in an unrelated
/// folder makes the batch damaged. An item in a subfolder of it is not, with
/// or without an item in the folder itself. Items dropped from several folders name none, so
/// such a journal is bound only as the rest of this says. An old name that is a device name
/// (`CON`, `NUL`, `COM1`) is taken only with the item's file id, or its stamp where the drive gave
/// no id, so Undo renames onto it only the very file it renamed; and a temporary name that is one
/// (`aux.c.viberename-1`) only when it is made of the item's own old name.
pub fn sound(b: &Batch, id: &str) -> bool {
    let n = b.items.len();
    // One pass over the items and one over the roots, whatever the journal holds (`load`
    // runs this at start, for up to `scan::MAX_ITEMS` items).
    let bound = if b.roots.is_empty() {
        // A journal from before roots were kept: under the folder its place names, when that is
        // one folder.
        labelled_dir(&b.folder).is_none_or(|top| {
            let top = plan::key(top);
            b.items.iter().all(|it| under(&plan::key(&it.dir), &top))
        })
    } else {
        // At most one root per volume: an item is under its own volume's root or under none.
        let mut by_volume: HashMap<String, String> = HashMap::with_capacity(b.roots.len());
        b.roots.len() <= n
            && b.roots.iter().all(|r| plain(&r.dir) && by_volume.insert(volume_key(&r.dir), plan::key(&r.dir)).is_none())
            && b.items.iter().all(|it| by_volume.get(&volume_key(&it.dir)).is_some_and(|r| under(&plan::key(&it.dir), r)))
    };
    b.id == id
        && b.at.len() == n
        && (b.done.is_empty() || b.done.len() == n)
        && b.failed.keys().all(|&k| k < n)
        && b.waiting.as_ref().is_none_or(|w| w.items.iter().all(|&k| k < n))
        && b.at.iter().all(|a| journal_name(a))
        && bound
        && b.spellings.iter().all(|s| plain(&s.dir) && plain(&s.typed))
        && b.items.iter().all(|it| {
            plain(&it.dir)
                && journal_name(&it.from)
                && (it.id.is_some() || it.stamp.is_some() || !reserved(&it.from))
                && (it.to == it.from || names::name_problem(&it.to).is_none())
                && it.temp.as_deref().is_none_or(|t| names::name_problem(t).is_none() || (reserved(t) && plan::is_temp_name(t, &it.from)))
        })
}

/// A device name (`CON`, `NUL`, `COM1`, `aux.c`): one a plain path reaches as the device.
fn reserved(n: &str) -> bool {
    matches!(names::name_problem(n), Some(names::Problem::Reserved(_)))
}

/// A full path without `.` or `..`.
fn plain(d: &Path) -> bool {
    use std::path::Component;
    d.is_absolute() && !d.components().any(|c| matches!(c, Component::CurDir | Component::ParentDir))
}

/// The one folder a batch's place names (`Batch::folder`, as `source_label` writes it): the
/// folder picked (its full path), or the folder items were dropped from ("3 dropped items in
/// C:\P"). None for "5 dropped items from 2 folders", or anything that is no full path.
fn labelled_dir(folder: &str) -> Option<&Path> {
    let count = |k: &str| !k.is_empty() && k.chars().all(|c| c.is_ascii_digit() || c == '\u{a0}');
    let dropped = folder.split_once(" in ").filter(|(n, _)| n.split_once(' ').is_some_and(|(k, w)| count(k) && (w == "dropped item" || w == "dropped items")));
    let p = Path::new(dropped.map_or(folder, |(_, p)| p));
    plain(p).then_some(p)
}

/// `dir` is `root` or lies under it, by their `plan::key`s (case-blind, whole parts).
fn under(dir: &str, root: &str) -> bool {
    dir == root || dir.strip_prefix(root).is_some_and(|rest| rest.starts_with('\\'))
}

/// The volume part of a path (`C:`, `\\server\share`), case-blind.
fn volume_key(p: &Path) -> String {
    match p.components().next() {
        Some(std::path::Component::Prefix(px)) => fold(&px.as_os_str().to_string_lossy()),
        _ => String::new(),
    }
}

/// Is `at` (`drive`'s word for a path) a network share, `\\server\share` (it was called a
/// drive)?
pub fn is_share(at: &str) -> bool {
    use std::path::{Component, Prefix};
    matches!(Path::new(at).components().next(), Some(Component::Prefix(px)) if matches!(px.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
}

/// "share" or "drive", for `at` as `drive` names it.
fn drive_word(at: &str) -> &'static str {
    if is_share(at) { "share" } else { "drive" }
}

/// The drive or share of a path as Explorer names it: `E:`, `\\server\share`.
fn drive(p: &Path) -> String {
    use std::path::{Component, Prefix};
    match p.components().next() {
        Some(Component::Prefix(px)) => match px.kind() {
            Prefix::Disk(l) | Prefix::VerbatimDisk(l) => format!("{}:", (l as char).to_ascii_uppercase()),
            Prefix::UNC(s, h) | Prefix::VerbatimUNC(s, h) => format!(r"\\{}\{}", s.to_string_lossy(), h.to_string_lossy()),
            _ => px.as_os_str().to_string_lossy().into_owned(),
        },
        _ => p.display().to_string(),
    }
}

/// Why an item out of reach was left as it is; `at`, the drive or folder `why` is about.
/// Another drive at its letter now is said as such (it was said as an unplugged one,
/// while Explorer shows that letter, and often a folder of that name, right there).
fn unreached_words(why: Reach, at: &str) -> String {
    match why {
        Reach::Away => "its folder could not be reached, so it was left as it is".into(),
        Reach::Other => format!("{at} is a different {} now, so it was left as it is", drive_word(at)),
        Reach::Changed => format!("{at} is not the folder this rename was made in now, so it was left as it is"),
    }
}

/// The batch's roots: per volume, the deepest folder all its item folders there are in, each
/// with its identity now.
fn roots_of(items: &[Item]) -> Vec<Root> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for it in items {
        match dirs.iter_mut().find(|d| volume_key(d) == volume_key(&it.dir)) {
            Some(d) => {
                let common: PathBuf = d.components().zip(it.dir.components()).take_while(|(a, b)| fold(&a.as_os_str().to_string_lossy()) == fold(&b.as_os_str().to_string_lossy())).map(|(a, _)| a).collect();
                *d = common;
            }
            None => dirs.push(it.dir.clone()),
        }
    }
    dirs.into_iter().map(|dir| Root { id: fsx::identity(&dir), serial: fsx::volume_serial(&dir).serial(), dir }).collect()
}

/// A root that is not the folder it was when the batch began (replaced, moved, or a link put at
/// its path since): its items are not there. By file id, where it had one.
fn root_changed(b: &Batch) -> Option<&Root> {
    b.roots.iter().find(|r| r.id.is_some() && fsx::identity(&r.dir) != r.id)
}

/// The volumes (`volume_key`) whose root is on another volume now than when the batch began:
/// another stick, card or share at the same letter. Their items are not reached, never
/// "deleted since": whatever answers at their paths now is not where they are. With each, whether
/// it is said as another drive at the letter (`other_drive_there`), or as away.
fn away_volumes(b: &Batch) -> HashMap<String, bool> {
    b.roots.iter().filter(|r| swapped(r.serial, fsx::volume_serial(&r.dir))).map(|r| (volume_key(&r.dir), other_drive_there(&r.dir))).collect()
}

/// Is the other serial read for a root (`away_volumes`) the drive or share at its letter? Only when
/// the folder that serial was read from (the nearest one on the way up that opens) is on the
/// volume of the path's own drive, with nothing below it on the way that is there but does not
/// open (through a mount point or a junction whose volume is away, the walk read the
/// serial of the drive the mount point is on, and Undo said "C: is now a different drive", asking
/// to put back a drive that is in). Otherwise it is away: its items are left alone all the same.
fn other_drive_there(dir: &Path) -> bool {
    let mut p = dir;
    let mut below: Option<&Path> = None;
    while !fsx::opens(p) {
        below = Some(p);
        match p.parent() {
            Some(up) => p = up,
            None => return false,
        }
    }
    // The first folder on the way that does not open: gone from the one that does (only names
    // that volume does not hold), or there and not answering.
    if let Some(b) = below {
        match fsx::stat(b) {
            Ok(f) if f.is_dir() => return false,
            Ok(_) => {}
            Err(e) if fsx::is_gone(&e) => {}
            Err(_) => return false,
        }
    }
    let top = dir.ancestors().last().unwrap_or(dir);
    p == top || fsx::volume_serial(p) == fsx::volume_serial(top)
}

/// Is a root kept with serial `then` on another volume now (`now`)? One that opens but gives no
/// serial now is not taken for the same one (some redirectors and user-mode file systems
/// give none). Nothing opening at all is the drive away: `unanswered`'s rule. A journal from
/// before serials were kept (`then` None) behaves as before.
fn swapped(then: Option<u32>, now: fsx::Volume) -> bool {
    match (then, now) {
        (Some(s), fsx::Volume::Serial(n)) => n != s,
        (Some(_), fsx::Volume::NoSerial) => true,
        _ => false,
    }
}

/// Why item `it` out of reach, in folder `dir` now, was not reached, and the drive or folder that
/// is about (`away`: `away_volumes`; `changed`: the root that is not the same folder now).
fn reach_of(it: &Item, dir: &Path, away: &HashMap<String, bool>, changed: Option<&str>) -> (Reach, String) {
    if let Some(&other) = away.get(&volume_key(&it.dir)) {
        if other { (Reach::Other, drive(&it.dir)) } else { (Reach::Away, dir.display().to_string()) }
    } else if let Some(root) = changed {
        (Reach::Changed, root.to_string())
    } else {
        (Reach::Away, dir.display().to_string())
    }
}

pub fn replay(at: &[String], log: &str) -> (Vec<String>, HashMap<usize, String>) {
    let mut cur = at.to_vec();
    let mut failed = HashMap::new();
    let complete = match log.rfind('\n') {
        Some(i) => &log[..i],
        None => "",
    };
    for line in complete.lines() {
        let mut p = line.splitn(3, '\t');
        let (Some(k), Some(i), Some(v)) = (p.next(), p.next().and_then(|i| i.parse::<usize>().ok()), p.next()) else { continue };
        if i >= cur.len() {
            continue;
        }
        match k {
            // A name that is no name (a tampered log) is not taken: the disk decides there.
            "m" if journal_name(v) => cur[i] = v.to_string(),
            "f" => {
                failed.insert(i, v.to_string());
            }
            _ => {}
        }
    }
    (cur, failed)
}

fn new_id() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
    format!("{ms:015}-{:05}-{:03}", std::process::id() % 100_000, N.fetch_add(1, Ordering::Relaxed) % 1000)
}

/// When this computer started, in unix seconds (now minus the time since boot).
pub fn boot_time() -> u64 {
    let up = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() } / 1000;
    unix_now().saturating_sub(up)
}

/// Was `boot` (a journal's) this same session? A few seconds of slack: the two clocks are read
/// apart, and the wall clock may be nudged.
fn same_session(boot: u64) -> bool {
    boot != 0 && boot.abs_diff(boot_time()) <= 10
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

// ---------- where things are ----------

/// Each item's folder as it is named now, given where the batch's folders are (`cur`).
pub fn dirs_now(items: &[Item], cur: &[String]) -> Vec<PathBuf> {
    let folders: Vec<(PathBuf, String, String)> =
        items.iter().zip(cur).filter(|(i, _)| i.is_dir).map(|(i, c)| (i.dir.clone(), i.from.clone(), c.clone())).collect();
    let moved = plan::Remap::new(&plan::folder_moves(&folders));
    items.iter().map(|i| moved.map(&i.dir)).collect()
}

/// The names in each folder now (for temporary names), by `plan::key`.
fn existing(dirs: &[PathBuf]) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    for d in dirs {
        let k = plan::key(d);
        out.entry(k).or_insert_with(|| fsx::list(d).map(|v| v.into_iter().map(|f| f.name).collect()).unwrap_or_default());
    }
    out
}

/// What a run did, for the toast and its Copy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Items that ended where the run wanted them.
    pub ok: usize,
    pub folders_ok: usize,
    /// (full path, why) for items that did not.
    pub failed: Vec<(String, String)>,
    /// (full path, why) for items left alone on purpose (Undo: changed since).
    pub skipped: Vec<(String, String)>,
    pub batch: Option<String>,
    /// (full path before, full path now) of every item that moved in this run.
    pub moved: Vec<(PathBuf, PathBuf)>,
    /// Undo: items it could not look at (their folder not reached, or the look refused), still
    /// to undo; the batch then stays in History for a later Undo.
    pub still: usize,
    /// Recovery: the batch stays unfinished, and the next start asks about it again.
    pub again: bool,
    /// Recovery: items it could not reach and gave up on: left as they are.
    pub given_up: usize,
    /// Give up found more out of reach than the question said: nothing was done, and
    /// this is the batch to ask about again, with the new number.
    pub ask_again: Option<Box<Batch>>,
    /// Rename or Undo: the items moved as the report says, but the journal could not be finished (why,
    /// in words): the batch stays unfinished on disk, so the next start finishes or rolls it back.
    /// The window shows it as the error it always was; the command line reports what moved.
    pub unfinished: Option<String>,
}

impl Report {
    /// The batch an Undo of this run would take back: kept whenever anything moved (an item
    /// stranded in a temporary name too), so the toast offers what History offers.
    pub fn undo_batch(&self) -> Option<String> {
        self.batch.clone().filter(|_| !self.moved.is_empty())
    }

    pub fn text(&self) -> String {
        let mut s = String::new();
        for (p, why) in self.failed.iter().chain(&self.skipped) {
            s.push_str(&format!("{p}: {why}\n"));
        }
        s
    }
}

/// Move `targets` (batch item -> wanted name) from where they are now, planned and journaled
/// into `b`'s log. Returns per item why it did not get there.
/// `exact`: every item is where `cur` says (else a recovery of this run must not take the
/// journal at its word, even in this session).
fn run_moves(
    j: &Journal,
    b: &mut Batch,
    cur: &mut [String],
    targets: &[(usize, String)],
    exact: bool,
    mover: &mut dyn Mover,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<HashMap<usize, String>, String> {
    let dirs = dirs_now(&b.items, cur);
    let mut moves = Vec::new();
    let mut ids = Vec::new();
    for (i, to) in targets {
        if cur[*i] != *to {
            moves.push(Move { dir: dirs[*i].clone(), from: cur[*i].clone(), to: to.clone() });
            ids.push(*i);
        }
    }
    let used: Vec<PathBuf> = moves.iter().map(|m| m.dir.clone()).collect();
    let p = plan::plan(&moves, &existing(&used))?;
    for g in &p.groups {
        for it in &g.items {
            if let Some(t) = &it.temp {
                b.items[ids[it.id]].temp = Some(t.clone());
            }
        }
    }
    // The window's mover holds the run's folders now, before the batch is saved (`Mover::start`).
    mover.start(&dirs, &b.items, cur, &ids)?;
    b.at = cur.to_vec();
    b.boot = if exact { boot_time() } else { 0 };
    let journal = |e: std::io::Error| format!("the journal could not be written ({e})");
    j.save(b).map_err(journal)?;
    let mut log = j.open_log(b).map_err(journal)?;
    mover.begin()?;
    let failed = execute(&p, &ids, cur, mover, &mut log, progress);
    let _ = log.file.flush();
    Ok(failed)
}

/// The finished run's outcome: who reached `want`, who did not and why.
fn report(b: &Batch, cur: &[String], want: &[(usize, String)], failed: &HashMap<usize, String>) -> Report {
    let dirs = dirs_now(&b.items, cur);
    // `b.at` still says where the run began.
    let before = dirs_now(&b.items, &b.at);
    let mut r = Report { batch: Some(b.id.clone()), ..Report::default() };
    for i in 0..cur.len() {
        if cur[i] != b.at[i] {
            r.moved.push((before[i].join(&b.at[i]), dirs[i].join(&cur[i])));
        }
    }
    for (i, w) in want {
        if cur[*i] == *w {
            r.ok += 1;
            if b.items[*i].is_dir {
                r.folders_ok += 1;
            }
        } else {
            let why = failed.get(i).cloned().unwrap_or_else(|| "not renamed".into());
            r.failed.push((dirs[*i].join(&cur[*i]).display().to_string(), why));
        }
    }
    r
}

/// A dropped list after a run: each path that moved, at its new place. One key per path, looked
/// up: 20 000 dropped items renamed stay quick on the UI thread.
pub fn follow(paths: &mut [PathBuf], moved: &[(PathBuf, PathBuf)]) {
    let by: HashMap<String, &PathBuf> = moved.iter().map(|(from, to)| (plan::key(from), to)).collect();
    for p in paths.iter_mut() {
        if let Some(to) = by.get(&plan::key(&fsx::normalize(p))) {
            *p = (*to).clone();
        }
    }
}

// ---------- the operations ----------

/// One rename of the preview: in `dir`, `from` becomes `to`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rename {
    pub dir: PathBuf,
    pub from: String,
    pub to: String,
    pub is_dir: bool,
}

/// What the preview saw of an item: its size and modified time (a file's; a folder's change
/// with what is inside it, so only that it is still a folder counts), and its file id when one
/// was taken (`fsx::ids`: the command line's saved plans take it, src/cli.rs; the window's
/// preview lists no ids and passes None).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    pub size: u64,
    pub modified: u64,
    pub id: Option<u128>,
}

/// Is each item still what the preview showed? The preview is a plan, not a fact: right
/// before the batch runs, every folder is read again, and an item that is gone, renamed, or a
/// file whose size or time changed since gets its reason (it is left out of the batch: a Date
/// or Template step may name it from facts that no longer hold). An item seen with a file id
/// must still be that very file under its name (another file put in its place since is not it);
/// its folder's ids are read only then. A folder that cannot be read now, or whose ids cannot,
/// is not taken on trust either. None: as previewed.
pub fn changed_since(renames: &[Rename], seen: &[Seen]) -> Vec<Option<String>> {
    type Here = (HashMap<String, fsx::Found>, HashSet<String>);
    let mut listed: HashMap<String, Option<Here>> = HashMap::new();
    let mut ids: HashMap<String, Option<HashMap<String, u128>>> = HashMap::new();
    renames
        .iter()
        .zip(seen)
        .map(|(r, s)| {
            let here = listed.entry(plan::key(&r.dir)).or_insert_with(|| {
                fsx::list(&r.dir).ok().map(|v| {
                    let folded = v.iter().map(|f| fold(&f.name)).collect();
                    (v.into_iter().map(|f| (f.name.clone(), f)).collect(), folded)
                })
            });
            let Some((here, folded)) = here else { return Some("its folder could not be read just now".into()) };
            match here.get(&r.from) {
                None if folded.contains(&fold(&r.from)) => Some("renamed since the preview".into()),
                None => Some("it is no longer there".into()),
                Some(f) if f.is_dir() != r.is_dir => Some("changed since the preview".into()),
                Some(f) if !r.is_dir && (f.size, f.modified) != (s.size, s.modified) => Some("changed since the preview".into()),
                Some(_) => {
                    let id = s.id?;
                    match ids.entry(plan::key(&r.dir)).or_insert_with(|| fsx::ids(&r.dir).map(|v| v.into_iter().collect())) {
                        None => Some("its folder could not be checked just now".into()),
                        Some(m) if m.get(&r.from) != Some(&id) => Some("another file has this name now".into()),
                        Some(_) => None,
                    }
                }
            }
        })
        .collect()
}

/// Rename a batch: journal it, run it, finish the journal. Nothing is renamed if the journal
/// cannot be written.
pub fn rename(j: &Journal, folder: &str, renames: &[Rename], mover: &mut dyn Mover, progress: &mut dyn FnMut(usize, usize)) -> Result<Report, String> {
    rename_as(j, &new_id(), folder, renames, mover, progress)
}

/// A new batch id, for a caller that records it before the batch runs (`rename_as`).
pub fn new_batch_id() -> String {
    new_id()
}

/// `rename` under an id the caller chose first (`new_batch_id`): the command line writes it into
/// its plan's applied mark before the first rename, so a later look at the journal tells whether
/// that run ever started (src/cli.rs `claim`).
pub fn rename_as(j: &Journal, id: &str, folder: &str, renames: &[Rename], mover: &mut dyn Mover, progress: &mut dyn FnMut(usize, usize)) -> Result<Report, String> {
    rename_typed(j, id, folder, renames, None, None, &|_| None, mover, progress)
}

/// `rename_as` with `typed`: for a folder the renames name, the spelling the person typed when it
/// differs (the command line hands the engine the folders it walked: `Batch::spellings`); and
/// `ids`: each rename's file id as the caller proved it (the command line's plan ids, one per
/// rename, the very ids its mover proves before each rename), recorded as they are and never read
/// by path; None (the window): read from one listing per folder (`fill_ids`), as always.
/// `stamps`: likewise each rename's size and time as the caller proved them, for an item without
/// an id (the command line's plan rows: a file's size and last write); what is not given there
/// (the window's, and a folder's creation time) is read from the entry itself (`fill_stamps`).
#[allow(clippy::too_many_arguments)]
pub fn rename_typed(j: &Journal, id: &str, folder: &str, renames: &[Rename], ids: Option<&[Option<u128>]>, stamps: Option<&[Option<Stamp>]>, typed: &dyn Fn(&Path) -> Option<PathBuf>, mover: &mut dyn Mover, progress: &mut dyn FnMut(usize, usize)) -> Result<Report, String> {
    if ids.is_some_and(|v| v.len() != renames.len()) || stamps.is_some_and(|v| v.len() != renames.len()) {
        return Err("Nothing was renamed: the file ids do not match the renames".into());
    }
    let mut items: Vec<Item> = renames
        .iter()
        .enumerate()
        .filter(|(_, r)| r.from != r.to)
        .map(|(k, r)| Item { dir: r.dir.clone(), from: r.from.clone(), to: r.to.clone(), is_dir: r.is_dir, temp: None, id: ids.and_then(|v| v[k]), given_up: false, stamp: stamps.and_then(|v| v[k]) })
        .collect();
    if items.is_empty() {
        return Ok(Report::default());
    }
    // The batch is this run's from before it is first saved until it is done (the per-batch
    // claim, `Journal::claim`): a recovery started meanwhile (another window's start, the
    // command line's recover) is told it is busy instead of rewriting it.
    let journal_err = |e: std::io::Error| format!("Nothing was renamed: the journal could not be written ({e})");
    j.ready().map_err(journal_err)?;
    let _claim = j.claim(id).map_err(|e| match e {
        ClaimError::Io(e) => journal_err(e),
        ClaimError::Busy => "Nothing was renamed: another VibeRename holds this batch".to_string(),
        ClaimError::Blocked(p) => format!("Nothing was renamed: {} is in the way of the journal", p.display()),
        ClaimError::Linked(p) => format!("Nothing was renamed: {} is a link in the way of the journal", p.display()),
    })?;
    if ids.is_none() {
        fill_ids(&mut items);
    }
    fill_stamps(&mut items);
    let at: Vec<String> = items.iter().map(|i| i.from.clone()).collect();
    let n = items.len();
    let roots = roots_of(&items);
    let mut spellings: Vec<Spelling> = Vec::new();
    for it in &items {
        if let Some(t) = typed(&it.dir).filter(|t| plan::key(t) != plan::key(&it.dir) && plain(t))
            && !spellings.iter().any(|s| plan::key(&s.dir) == plan::key(&it.dir))
        {
            spellings.push(Spelling { dir: it.dir.clone(), typed: t });
        }
    }
    let mut b = Batch { id: id.to_string(), time: unix_now(), folder: folder.to_string(), state: State::Running, items, at, failed: HashMap::new(), done: vec![false; n], boot: 0, roots, partly: false, given_up: false, waiting: None, spellings };
    let mut cur = b.at.clone();
    let want: Vec<(usize, String)> = b.items.iter().enumerate().map(|(i, it)| (i, it.to.clone())).collect();
    // Nothing was renamed when the run could not start (its journal not written, or its log not
    // opened after the batch was saved): the batch goes too, so it never looks like a rename that
    // ran (a plan's applied mark asks the journal whether its batch exists).
    let failed = match run_moves(j, &mut b, &mut cur, &want, true, mover, progress) {
        Ok(f) => f,
        Err(e) => {
            j.remove(&b.id);
            return Err(format!("Nothing was renamed: {e}"));
        }
    };
    let mut r = report(&b, &cur, &want, &failed);
    b.state = State::Done;
    b.done = b.items.iter().zip(&cur).map(|(it, c)| *c == it.to).collect();
    b.at = cur;
    b.failed = failed;
    // An item stranded in a temporary name moved: the batch is kept, so Undo can take it home.
    if r.moved.is_empty() {
        j.remove(&b.id); // nothing to undo
    } else {
        if let Err(e) = j.save(&b) {
            r.unfinished = Some(format!("Renamed, but the journal could not be finished ({e}); Undo may not know this batch"));
            return Ok(r);
        }
        j.drop_log(&b.id);
        j.prune();
    }
    Ok(r)
}

/// Why `id` cannot be undone now, if it cannot.
pub fn undo_blocked(j: &Journal, id: &str) -> Option<String> {
    let all = j.all();
    let Some(pos) = all.iter().position(|b| b.id == id) else { return Some("This batch is no longer in the history".into()) };
    let cache = std::cell::RefCell::new(CanonCache::new());
    blocked(&all, pos, &|id| j.live(id), &|k| j.canonical_with(&all[k], &mut cache.borrow_mut()))
}

/// Why `all[pos]` cannot be undone (`all` newest first), if it cannot. `live`: is that batch
/// being run right now (by another VibeRename)?
///
/// `canon(k)`: batch `all[k]` as overlaps are judged (`Journal::canonical`); a batch that cannot be
/// put in that form overlaps every other (never a guess that nothing is in the way).
fn blocked<'c>(all: &[Batch], pos: usize, live: &dyn Fn(&str) -> bool, canon: &dyn Fn(usize) -> Option<std::borrow::Cow<'c, Batch>>) -> Option<String> {
    let b = &all[pos];
    let given_up = b.given_up_count();
    // A batch with items given up on says so, never "Already undone" or "Nothing of it is left to
    // undo" alone. An Undone one an older build left with `partly` set is
    // undone.
    if b.state == State::Undone {
        return Some(if given_up == 0 { "Already undone".into() } else { given_up_why(given_up, undone_count(b) > 0) });
    }
    if b.unfinished() {
        return Some("This batch did not finish".into());
    }
    if !(0..b.items.len()).any(|i| b.to_undo(i)) {
        return Some(if given_up == 0 { "Nothing of it is left to undo".into() } else { given_up_why(given_up, false) });
    }
    let mine = canon(pos).map(|c| touched(&c));
    let mine_text = touched(b);
    for (k, newer) in all[..pos].iter().enumerate().filter(|(_, n)| n.state != State::Undone) {
        let theirs = canon(k).map(|c| touched(&c));
        // The batches' own text overlapping blocks too: a canonical form taken from a
        // root above a junction keeps the text below it, so neither comparison alone sees all.
        let touch = overlaps(&mine_text, &touched(newer))
            || match (&mine, &theirs) {
                (Some(a), Some(t)) => overlaps(a, t),
                _ => true,
            };
        if touch {
            if newer.unfinished() && live(&newer.id) {
                return Some("Another VibeRename is renaming these items right now".into());
            }
            if newer.unfinished() {
                return Some("An interrupted rename of these items must be finished or rolled back first".into());
            }
            return Some("A newer rename changed some of these items: undo that one first".into());
        }
    }
    None
}

/// What History shows of a batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub id: String,
    pub time: u64,
    pub folder: String,
    /// Items the rename renamed (files and folders).
    pub files: usize,
    pub folders: usize,
    pub undone: bool,
    /// Partly undone: an Undo could not look at every item, so it stays for a later Undo (the
    /// toast said how many; History only says so, as items renamed by hand since also count
    /// here, and a later Undo passes them over). With `undone`: undone but for items given up
    /// on.
    pub partly: bool,
    /// Items it undid (the rename renamed them, the journal has them at their old names now, and
    /// they were not given up on): what History counts for a batch with items given up on.
    pub back: usize,
    /// How many of its items were given up on, and the last known full names of the first
    /// few (`GIVEN_UP_SHOWN`), which History shows.
    pub given_up: usize,
    pub given_up_at: Vec<String>,
    /// Something of it is still to undo, by the journal (the toolbar's Undo and Ctrl+Z
    /// pass over a batch with nothing left).
    pub left: bool,
    /// Why it cannot be undone now (None: it can).
    pub blocked: Option<String>,
    /// It proves itself by what can be checked now (`tied`); true when `summaries` was not asked
    /// to check (only a portable copy's window asks).
    pub tied: bool,
    /// The folders its items are in by its roots (`places`), whatever its place's label says.
    pub places: Vec<PathBuf>,
}

/// Whether batch `b` proves itself by what can be checked now, as VibeRename records every rename
/// it makes: at least one root; where a folder's volume keeps file ids now (NTFS, ReFS), each root
/// there with its folder's identity and each item there with its file id, which Undo and recovery
/// prove before anything is touched (a volume serial or a stamp proves nothing there: anyone can
/// copy a serial, and a folder's stamp with no creation time fits any folder); where it keeps
/// none (FAT, exFAT), a root's identity or its volume's serial, and an item's file id or stamp (a
/// folder's with its creation time). Whether a volume keeps ids is asked of each root's drive by
/// its letter alone (`fsx::drive_keeps_ids`), never by opening a folder of the batch, and an item
/// takes its root's answer (`sound` keeps every item under its own volume's root). A root that
/// gives no answer (a mapped or network drive, a `\\` path, a drive that cannot be asked now)
/// proves nothing. Anyone who held a stick can write a portable copy's journal, so the window
/// shows a batch there that is not tied with where its items are, and acts on it only when it is
/// picked by hand (src/controller.rs). It may wait on a drive: never asked on the window's thread.
pub fn tied(b: &Batch) -> bool {
    tied_by(b, &mut fsx::drive_keeps_ids)
}

/// `tied`, with `keeps` saying whether a root's volume keeps file ids (asked once per root).
fn tied_by(b: &Batch, keeps: &mut dyn FnMut(&Path) -> Option<bool>) -> bool {
    let by_volume: HashMap<String, Option<bool>> = b.roots.iter().map(|r| (volume_key(&r.dir), keeps(&r.dir))).collect();
    let ids_kept = |d: &Path| by_volume.get(&volume_key(d)).copied().flatten();
    !b.roots.is_empty()
        && b.roots.iter().all(|r| match ids_kept(&r.dir) {
            Some(true) => r.id.is_some(),
            Some(false) => r.id.is_some() || r.serial.is_some(),
            None => false,
        })
        && b.items.iter().all(|it| match ids_kept(&it.dir) {
            Some(true) => it.id.is_some(),
            // A folder's stamp with no creation time fits any folder: FAT and exFAT keep one, so a
            // folder VibeRename renamed there always has it.
            Some(false) => it.id.is_some() || it.stamp.is_some_and(|s| !it.is_dir || s.created != 0),
            None => false,
        })
}

/// The folders batch `b` renamed in, as its roots say (its items' folders in a journal from
/// before roots were kept), each once.
pub fn places(b: &Batch) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    let dirs: Vec<&PathBuf> = if b.roots.is_empty() { b.items.iter().map(|it| &it.dir).collect() } else { b.roots.iter().map(|r| &r.dir).collect() };
    for d in dirs {
        if !v.iter().any(|p| plan::key(p) == plan::key(d)) {
            v.push(d.clone());
        }
    }
    v
}

/// How many given-up names History shows per batch (the rest is counted).
pub const GIVEN_UP_SHOWN: usize = 5;

/// Why a batch with `n` items given up on cannot be undone: `some_undone`, it
/// was undone but for those.
fn given_up_why(n: usize, some_undone: bool) -> String {
    let keep = if n == 1 { "it keeps the name it has now" } else { "they keep the names they have now" };
    if some_undone {
        format!("Undone except for the {} VibeRename gave up on: {keep}", crate::scan::group(n))
    } else {
        format!("VibeRename gave up on {} of these, so there is nothing it can undo: {keep}", crate::scan::group(n))
    }
}

/// Items of `b` it undid: renamed by the rename, at their old names now, not given up on.
fn undone_count(b: &Batch) -> usize {
    (0..b.items.len()).filter(|&i| b.done.get(i) == Some(&true) && b.at[i] == b.items[i].from && !b.items[i].given_up).count()
}

/// The finished batches, newest first, read once. `tie`: check whether each proves itself
/// (`tied`), which asks its folders' drives.
pub fn summaries(j: &Journal, tie: bool) -> Vec<Summary> {
    // Over every batch, so an unfinished newer one blocks what it touched.
    let all: Vec<Batch> = j.all();
    // Each batch put in canonical form at most once for all the comparisons (the window's form
    // walks its folders).
    let canon: Vec<std::cell::OnceCell<Option<std::borrow::Cow<Batch>>>> = all.iter().map(|_| std::cell::OnceCell::new()).collect();
    let cache = std::cell::RefCell::new(CanonCache::new());
    let canon_of = |k: usize| canon[k].get_or_init(|| j.canonical_with(&all[k], &mut cache.borrow_mut())).as_ref().map(|c| std::borrow::Cow::Borrowed(c.as_ref()));
    (0..all.len())
        .filter(|&i| !all[i].unfinished())
        .map(|i| {
            let b = &all[i];
            // Items given up on are not counted as renamed: they are counted on their own.
            let done = |dir: bool| b.items.iter().zip(&b.done).filter(|(it, d)| **d && it.is_dir == dir && !it.given_up).count();
            let back = undone_count(b);
            // Done: the rest is still to undo. Undone: undone but for items given up on, by its own
            // flag; an older build's Undone with `partly` set is fully undone.
            let partly = match b.state {
                State::Done => b.partly,
                State::Undone => b.given_up && back > 0,
                _ => false,
            };
            let dirs = dirs_now(&b.items, &b.at);
            let given_up_at = (0..b.items.len()).filter(|&k| b.items[k].given_up).take(GIVEN_UP_SHOWN).map(|k| dirs[k].join(&b.at[k]).display().to_string()).collect();
            Summary {
                id: b.id.clone(),
                time: b.time,
                folder: b.folder.clone(),
                files: done(false),
                folders: done(true),
                undone: b.state == State::Undone,
                partly,
                back,
                given_up: b.given_up_count(),
                given_up_at,
                left: b.state != State::Undone && (0..b.items.len()).any(|k| b.to_undo(k)),
                blocked: blocked(&all, i, &|id| j.live(id), &canon_of),
                tied: !tie || tied(b),
                places: places(b),
            }
        })
        .collect()
}

/// Every path a batch's renamed items had or have (case-blind keys).
fn touched(b: &Batch) -> HashSet<String> {
    let mut s = touched_as_written(b);
    // Each path under a folder the batch also knows in the person's spelling (`spellings`), in
    // that spelling too: the window's text check meets the junction's spelling it was typed in.
    if !b.spellings.is_empty() {
        let mut more = Vec::new();
        for p in &s {
            for sp in &b.spellings {
                let (w, t) = (plan::key(&sp.dir), plan::key(&sp.typed));
                if let Some(rest) = p.strip_prefix(w.as_str()).filter(|r| r.is_empty() || r.starts_with('\\')) {
                    more.push(format!("{t}{rest}"));
                }
            }
        }
        s.extend(more);
    }
    s
}

/// `touched` by the batch's own recorded text.
fn touched_as_written(b: &Batch) -> HashSet<String> {
    let dirs = dirs_now(&b.items, &b.at);
    let mut s = HashSet::new();
    if b.unfinished() {
        // `at` is where its run began, not where its items are: every name each may have.
        for (it, dir) in b.items.iter().zip(&dirs) {
            for d in [&it.dir, dir] {
                for n in [Some(&it.from), Some(&it.to), it.temp.as_ref()].into_iter().flatten() {
                    s.insert(plan::key(&d.join(n)));
                }
            }
        }
        return s;
    }
    // Items given up on are not its to undo, and do not block an older batch: that one's Undo
    // checks their names itself (`given_up_names`).
    for (i, (it, now)) in b.items.iter().zip(&b.at).enumerate() {
        if !b.to_undo(i) {
            continue;
        }
        s.insert(plan::key(&it.dir.join(&it.from)));
        s.insert(plan::key(&dirs[i].join(now)));
    }
    s
}

/// Every item that `batches` gave up on, by each folder it may be in (where the batch
/// planned it, and where the journal's word for its folders puts it), with that word.
fn given_up_names(batches: &[Batch]) -> HashMap<String, Vec<(&Item, &str)>> {
    let mut m: HashMap<String, Vec<(&Item, &str)>> = HashMap::new();
    for nb in batches.iter().filter(|nb| nb.items.iter().any(|it| it.given_up)) {
        let dirs = dirs_now(&nb.items, &nb.at);
        for (k, it) in nb.items.iter().enumerate().filter(|(_, it)| it.given_up) {
            let mut keys = vec![plan::key(&it.dir), plan::key(&dirs[k])];
            keys.dedup();
            for key in keys {
                m.entry(key).or_default().push((it, nb.at[k].as_str()));
            }
        }
    }
    m
}

/// May item `g`, given up on with journal word `said`, be under name `n` (case-blind)? Any name
/// its batch could have given it: old, new, the word, its planned or a numbered temporary one.
fn may_be_under(g: &Item, said: &str, n: &str) -> bool {
    // As Windows compares names (`fold`), and lower-cased for the temporary forms' patterns.
    let f = fold(n);
    let low = |s: &str| s.to_lowercase();
    let lowered = Item { from: low(&g.from), to: low(&g.to), temp: g.temp.as_deref().map(low), ..g.clone() };
    [Some(g.from.as_str()), Some(g.to.as_str()), Some(said), g.temp.as_deref()].into_iter().flatten().any(|m| fold(m) == f) || batch_name(&lowered, &low(said), &low(n))
}

/// May the item named `n` in folder `dir` be, or be inside, something `lost` holds?
/// Its own name in `dir`, then each folder on the way up to the top of the path, as
/// any folder given up on may be under that folder's name in the one above it.
fn under_given_up(lost: &HashMap<String, Vec<(&Item, &str)>>, dir: &Path, n: &str) -> bool {
    let hit = |at: &Path, n: &str, folder: bool| lost.get(&plan::key(at)).is_some_and(|v| v.iter().any(|(g, said)| (!folder || g.is_dir) && may_be_under(g, said, n)));
    if hit(dir, n, false) {
        return true;
    }
    let mut p = dir;
    while let (Some(up), Some(name)) = (p.parent(), p.file_name()) {
        if hit(up, &name.to_string_lossy(), true) {
            return true;
        }
        p = up;
    }
    false
}

/// Two sets of paths touch when one holds a path that the other holds, or holds a folder of.
fn overlaps(a: &HashSet<String>, b: &HashSet<String>) -> bool {
    let inside = |p: &str, set: &HashSet<String>| {
        let mut q = p;
        loop {
            if set.contains(q) {
                return true;
            }
            match q.rfind('\\') {
                Some(i) => q = &q[..i],
                None => return false,
            }
        }
    };
    a.iter().any(|p| inside(p, b)) || b.iter().any(|p| inside(p, a))
}

/// Does batch `b` touch `paths` (`plan::key`s): one of them is a path its items had or may have
/// (`touched`: every name an unfinished batch's items may be under), or a folder of one, or the
/// other way round (`overlaps`)? The command line's apply asks it of each interrupted batch, so
/// one cut short blocks only a plan over its own items.
pub fn touches(b: &Batch, paths: &HashSet<String>) -> bool {
    overlaps(&touched(b), paths)
}

/// Whether a batch cut short (no process running it now) touches the items of these renames:
/// a name it may have one under, before or after, or a folder of one (`touches`), by the text and
/// in the journal's canonical form. The window's Rename asks it, as the command line's apply does
/// (`blocking` in src/cli.rs): a rename over the items of a batch cut short would put other
/// files under the names its recovery looks for, and without file ids (FAT, exFAT) that recovery
/// would then rename those files.
pub fn interrupted_over(j: &Journal, renames: &[Rename]) -> bool {
    let open = j.unfinished();
    let items: Vec<Item> = renames.iter().filter(|r| r.from != r.to).map(|r| Item { dir: r.dir.clone(), from: r.from.clone(), to: r.to.clone(), is_dir: r.is_dir, temp: None, id: None, given_up: false, stamp: None }).collect();
    if open.is_empty() || items.is_empty() {
        return false;
    }
    // These renames as a batch under way: every name each item has before and after, in its
    // folder and where a renamed folder above takes it.
    let n = items.len();
    let at: Vec<String> = items.iter().map(|i| i.from.clone()).collect();
    let roots = roots_of(&items);
    let mine = Batch { id: String::new(), time: 0, folder: String::new(), state: State::Running, items, at, failed: HashMap::new(), done: vec![false; n], boot: 0, roots, partly: false, given_up: false, waiting: None, spellings: Vec::new() };
    let mut cache = CanonCache::new();
    let text = touched(&mine);
    let canon = j.canonical_with(&mine, &mut cache).map(|c| touched(&c));
    open.iter().any(|b| {
        overlaps(&touched(b), &text)
            || match (&canon, j.canonical_with(b, &mut cache)) {
                (Some(m), Some(c)) => overlaps(m, &touched(&c)),
                _ => false,
            }
    })
}

/// Folder `dir` does not answer now (a drive unplugged, a share down), told from one that is
/// gone. It is not a folder now, and either no folder above it answers (the drive or
/// share itself is away) or the nearest one that does still holds its name without it being
/// a folder that answers (a look refused, a mount point whose volume is away). One that the
/// nearest answering folder above does not hold was renamed, moved or deleted since.
fn unanswered(dir: &Path) -> bool {
    if fsx::is_dir(dir) {
        return false;
    }
    let mut p = dir;
    while let Some(up) = p.parent() {
        if fsx::is_dir(up) {
            return match fsx::stat(p) {
                // A file there now (not the folder): gone. A folder entry: it does not answer.
                Ok(f) => f.is_dir(),
                Err(e) => !fsx::is_gone(&e),
            };
        }
        p = up;
    }
    true
}

/// Undo's refusal when nothing could be reached because another drive or share is at the letter.
fn other_refusal(d: &str) -> String {
    let w = drive_word(d);
    format!("{d} is now a different {w} than the one this rename was made on, so nothing was undone. Put that {w} back to undo it")
}

/// Undo's refusal when nothing could be reached: the drive or share is away.
fn away_refusal(dir: &Path) -> String {
    format!(
        "Nothing was undone: {} could not be reached (is the drive unplugged or the network share down?). The rename stays in History, so you can undo it once the folder is back",
        dir.display()
    )
}

/// Rename batch `id` back, newest first. Items no longer named as we left them are skipped.
pub fn undo(j: &Journal, id: &str, mover: &mut dyn Mover, progress: &mut dyn FnMut(usize, usize)) -> Result<Report, String> {
    undo_with(j, id, false, mover, progress)
}

/// `undo`, and with `keep` (the command line's): the batch is settled `Undone` only when every item
/// it had left to undo went back; an item skipped (renamed or gone since, by a look by path) or
/// failed stays the batch's to undo, the batch stays Done (and as it was when nothing moved), so no
/// rename is ever left with nothing to take it back. The window's `undo` closes the batch once
/// every item was looked at, as always.
pub fn undo_with(j: &Journal, id: &str, keep: bool, mover: &mut dyn Mover, progress: &mut dyn FnMut(usize, usize)) -> Result<Report, String> {
    // Claimed before the journal is read: another process undoing or recovering this
    // batch now is busy, never a second writer of it.
    let _claim = take(j, id, "Another VibeRename is undoing or recovering this rename right now", "This batch is no longer in the history", "Nothing was undone")?;
    let all = j.all();
    let Some(pos) = all.iter().position(|b| b.id == id) else { return Err("This batch is no longer in the history".into()) };
    let cache = std::cell::RefCell::new(CanonCache::new());
    if let Some(why) = blocked(&all, pos, &|id| j.live(id), &|k| j.canonical_with(&all[k], &mut cache.borrow_mut())) {
        return Err(why);
    }
    let mut b = all[pos].clone();
    // What newer batches gave up on: names alone cannot tell those files from this
    // batch's items.
    let lost = given_up_names(&all[..pos]);
    if let Some(r) = root_changed(&b) {
        // One that does not answer is away (a drive with file ids unplugged), not another folder:
        // only a folder there that is another one is "not the folder".
        if unanswered(&r.dir) {
            return Err(away_refusal(&r.dir));
        }
        return Err(format!("{} is not the folder this batch renamed in now (replaced, moved or not readable), so nothing was undone", r.dir.display()));
    }
    let mut cur = b.at.clone();
    let dirs = dirs_now(&b.items, &cur);
    let mut want = Vec::new();
    let mut skipped = Vec::new();
    let mut listed: HashMap<String, Option<HashMap<u128, Vec<String>>>> = HashMap::new();
    // Items whose folder did not answer (a drive unplugged, a share down), with the drive at
    // their letter when it is another one now: nothing known.
    let mut unreached: Vec<(&Path, Option<String>)> = Vec::new();
    // Items whose look was refused: nothing known either.
    let mut unlooked = 0usize;
    let away = away_volumes(&b);
    for (i, it) in b.items.iter().enumerate() {
        // Anything not at its old name goes back: renamed ones, and one stranded in a temp name.
        // Not one given up on: it is not this batch's to undo.
        if !b.to_undo(i) {
            continue; // never renamed (or put back already, or given up on), nothing to undo
        }
        let p = dirs[i].join(&cur[i]);
        // Another drive at the same letter: not looked at, as a file with the same name
        // there is not this one.
        if let Some(&other) = away.get(&volume_key(&it.dir)) {
            // Said as another drive only where it is one; else as away.
            if other {
                let d = drive(&it.dir);
                skipped.push((p.display().to_string(), unreached_words(Reach::Other, &d)));
                unreached.push((&dirs[i], Some(d)));
            } else {
                skipped.push((p.display().to_string(), unreached_words(Reach::Away, "")));
                unreached.push((&dirs[i], None));
            }
            continue;
        }
        // Without a file id, a name that a file a newer batch gave up on may be under could hold
        // that file, not this one, and so could a folder above it whose name a folder
        // given up on may be under: what is in it may be that folder's. Left alone.
        // With an id, the id tells (below).
        if it.id.is_none() && [&dirs[i], &it.dir].into_iter().any(|d| under_given_up(&lost, d, &cur[i])) {
            skipped.push((p.display().to_string(), "VibeRename gave up on this one in a newer rename, so it cannot tell which file this is; check it in Explorer".into()));
            continue;
        }
        // With a file id, the name must still hold that file (not one put there since).
        let mut same_file = || {
            let Some(id) = it.id else { return true };
            match listed.entry(plan::key(&dirs[i])).or_insert_with(|| fsx::ids(&dirs[i]).map(by_id)) {
                Some(m) => m.get(&id).is_some_and(|v| v.iter().any(|n| *n == cur[i])),
                None => true,
            }
        };
        // "Gone" only when Windows says so and the item's folder answers; a look that was
        // refused is unknown, and so is one in a folder that does not answer. A
        // folder gone from one that answers above it was renamed, moved or deleted.
        // Without an id, the stamp the batch kept: a file of another size or last
        // write, a folder of another creation time, or another kind at the name is not this item.
        // A batch from before stamps were kept goes by the name, as it did.
        let same_stamp = |f: &fsx::Found| it.id.is_some() || (f.is_dir() == it.is_dir && it.stamp.is_none_or(|s| s.fits(f.is_dir(), f.size, f.modified, f.created)));
        match fsx::stat(&p) {
            Ok(f) if f.name == cur[i] && (!same_file() || !same_stamp(&f)) => skipped.push((p.display().to_string(), "another file has this name now; the renamed one was renamed since".into())),
            Ok(f) if f.name == cur[i] => want.push((i, it.from.clone())),
            Ok(f) => skipped.push((dirs[i].join(&f.name).display().to_string(), "renamed since".into())),
            Err(_) if unanswered(&dirs[i]) => {
                unreached.push((&dirs[i], None));
                skipped.push((p.display().to_string(), unreached_words(Reach::Away, "")));
            }
            // Its folder not a folder now and not unreached: gone too (a file at its name answers
            // "the directory name is invalid", not "not found").
            Err(e) if fsx::is_gone(&e) || !fsx::is_dir(&dirs[i]) => skipped.push((p.display().to_string(), "renamed, moved or deleted since".into())),
            Err(e) => {
                unlooked += 1;
                let why = RenameError { code: e.raw_os_error().unwrap_or(0) as u32 }.reason();
                skipped.push((p.display().to_string(), format!("it could not be checked ({why}), so it was left as it is")));
            }
        }
    }
    // An item that could not be looked at is not settled: closing the batch would lose its undo
    // for good. The batch then stays Done, with what was undone saved, and a later Undo
    // takes the rest (items back at their old names are passed over). One looked at and found
    // renamed or gone since is settled.
    let still = unreached.len() + unlooked;
    // Nothing to undo and nothing could even be looked at: closing the batch now would lose its
    // undo for when the drive or share is back. It stays as it is.
    if want.is_empty() && !unreached.is_empty() && unreached.len() == skipped.len() {
        return Err(match &unreached[0] {
            // Another drive at the letter is not an unplugged one.
            (_, Some(d)) => other_refusal(d),
            (dir, None) => away_refusal(dir),
        });
    }
    if want.is_empty() {
        let mut r = Report { batch: Some(b.id.clone()), skipped, still, ..Report::default() };
        r.ok = 0;
        if still == 0 && !keep {
            b.state = State::Undone;
            b.partly = false; // undone: nothing is still to undo
            let _ = j.save(&b);
        }
        return Ok(r);
    }
    b.state = State::Undoing;
    // Nothing moved when the run could not start (its log not opened after the batch was saved as
    // Undoing): the batch goes back as it was read, so it never looks like an undo cut short.
    let failed = match run_moves(j, &mut b, &mut cur, &want, true, mover, progress) {
        Ok(f) => f,
        Err(e) => {
            let _ = j.save(&all[pos]);
            return Err(format!("Nothing was undone: {e}"));
        }
    };
    let mut r = report(&b, &cur, &want, &failed);
    r.skipped = skipped;
    r.still = still;
    // Under `keep`: nothing moved, the batch stays as it was; something skipped or failed, it stays
    // Done (partly undone), those items still to undo.
    let kept = keep && r.moved.is_empty();
    let open = keep && (!r.skipped.is_empty() || !r.failed.is_empty());
    b.state = if still == 0 && !kept && !open { State::Undone } else { State::Done };
    b.partly = if kept { b.partly } else if open { b.partly || r.ok > 0 } else { still > 0 && (b.partly || r.ok > 0) };
    b.at = cur;
    if let Err(e) = j.save(&b) {
        let why = format!("Undone, but the journal could not be finished ({e})");
        if !keep || r.moved.is_empty() {
            return Err(why);
        }
        // The command line still needs to report the moves. Keep the log for recovery.
        r.unfinished = Some(why);
        return Ok(r);
    }
    j.drop_log(&b.id);
    Ok(r)
}

/// Each item's file id, from one listing per folder (None where the volume has no stable ids).
/// Each item without a file id gets its stamp (`Stamp`), as the entry is now, right before the
/// rename (which changes none of it): what the caller gave is kept; what is missing (all of it
/// for the window, a folder's creation time for the command line) is read from the entry by its
/// listing (`fsx::stat`, nothing opened). One that cannot be read keeps none: its Undo goes by
/// name and kind, as before stamps were kept.
fn fill_stamps(items: &mut [Item]) {
    for it in items.iter_mut().filter(|i| i.id.is_none()) {
        let missing = match it.stamp {
            None => true,
            Some(s) => it.is_dir && s.created == 0,
        };
        if !missing {
            continue;
        }
        if let Ok(f) = fsx::stat(&it.dir.join(&it.from))
            && f.is_dir() == it.is_dir
        {
            let now = Stamp::of(&f);
            it.stamp = Some(match it.stamp {
                Some(s) => Stamp { created: now.created, ..s },
                None => now,
            });
        }
    }
}

fn fill_ids(items: &mut [Item]) {
    let mut by_dir: HashMap<String, Option<HashMap<String, u128>>> = HashMap::new();
    for it in items.iter_mut() {
        let ids = by_dir.entry(plan::key(&it.dir)).or_insert_with(|| fsx::ids(&it.dir).map(|v| v.into_iter().map(|(n, id)| (fold(&n), id)).collect()));
        it.id = ids.as_ref().and_then(|m| m.get(&fold(&it.from)).copied());
    }
}

/// Where each item of an unfinished batch is, as recovery found it.
pub struct Located {
    /// Its name now; None: not found (see `unsure`).
    pub found: Vec<Option<String>>,
    /// Why items failed, by the log.
    pub failed: HashMap<usize, String>,
    /// Items without a file id whose state is ambiguous (more than one of their names there,
    /// or one another item may also have): left alone, never guessed.
    pub unsure: HashSet<usize>,
    /// Items under a batch folder that was not found: left alone with it.
    pub orphaned: HashSet<usize>,
    /// Items the user renamed or moved by hand since: found by id under a name the batch never
    /// gives (that name), or gone while another file has their journal name (None). Left alone.
    pub renamed_since: HashMap<usize, Option<String>>,
    /// Where the journal says each item is.
    pub said: Vec<String>,
    /// The log was taken at its word (the same session as the run, and it reads).
    pub exact: bool,
}

/// Could the batch (its run, an undo or a recovery) have given item `it` the name `n`?
fn batch_name(it: &Item, said: &str, n: &str) -> bool {
    // `plan::temp_name`'s two forms, bumped when taken; an undo or recovery parks from the new
    // name or a temporary one, so those prefixes too.
    let numbered = |rest: &str| !rest.is_empty() && rest.bytes().all(|c| c.is_ascii_digit());
    let temp_of = |base: &str| n.strip_prefix(base).and_then(|r| r.strip_prefix(".viberename-")).is_some_and(|r| numbered(r) || r.contains(".viberename-"));
    n == it.from
        || n == it.to
        || n == said
        || it.temp.as_deref() == Some(n)
        || temp_of(&it.from)
        || temp_of(&it.to)
        || n.strip_prefix("viberename-").and_then(|r| r.strip_suffix(".tmp")).is_some_and(numbered)
}

/// Where each item of an unfinished batch is. An item with a file id is found by it, under any
/// name the batch could have given it; under another name the user renamed it since, and it is
/// left alone. Without an id (FAT, exFAT; or hard links) there is one rule per session:
/// - the same session (no power cut or reboot since the run): every logged rename happened and
///   nothing unlogged but the very last call, so an item exactly at its logged name is there;
/// - otherwise, and for an item off its logged name, only what is unambiguous: exactly one of
///   its old, new and temporary names exists, and no other item of the batch has that name in
///   its own three. Anything else is left where it is ("check it in Explorer").
///
/// An item under a batch folder that was not found is left alone too: whatever folder now has
/// that folder's name is not where its children are.
pub fn locate(j: &Journal, b: &Batch) -> Located {
    let (mut cur, failed) = j.replay(b);
    let said = cur.clone();
    let mut found: Vec<Option<String>> = vec![None; cur.len()];
    let mut unsure = HashSet::new();
    let mut orphaned = HashSet::new();
    let mut renamed_since = HashMap::new();
    let exact = same_session(b.boot) && j.read_log(&b.id).is_some();
    let level = |i: usize| b.items[i].dir.components().count();
    let mut listed: HashMap<String, Option<HashMap<u128, Vec<String>>>> = HashMap::new();
    // Shallow folders first: where a folder really is decides where its children are looked for.
    let mut levels: Vec<usize> = (0..b.items.len()).map(level).collect();
    levels.sort();
    levels.dedup();
    for lv in levels {
        let dirs = dirs_now(&b.items, &cur);
        // Every name each item may have, by folder.
        let mut names: HashMap<String, HashMap<String, HashSet<usize>>> = HashMap::new();
        for (i, it) in b.items.iter().enumerate() {
            for n in [Some(&it.from), Some(&it.to), it.temp.as_ref()].into_iter().flatten() {
                names.entry(plan::key(&dirs[i])).or_default().entry(fold(n)).or_default().insert(i);
            }
        }
        // Batch folders not found (at shallower levels): nothing below them is looked for.
        let lost: Vec<String> = (0..b.items.len()).filter(|&f| b.items[f].is_dir && level(f) < lv && found[f].is_none()).map(|f| plan::key(&b.items[f].dir.join(&b.items[f].from))).collect();
        for i in 0..cur.len() {
            if level(i) != lv {
                continue;
            }
            let it = &b.items[i];
            let mine = plan::key(&it.dir);
            if lost.iter().any(|f| mine == *f || mine.starts_with(&format!("{f}\\"))) {
                orphaned.insert(i);
                continue;
            }
            let k = plan::key(&dirs[i]);
            if let Some(id) = it.id {
                let ids = listed.entry(k.clone()).or_insert_with(|| fsx::ids(&dirs[i]).map(by_id));
                if let Some(m) = ids {
                    // One name with that id: that is the item. More (hard links): by name below.
                    match m.get(&id).map(|v| v.as_slice()) {
                        None => {
                            // Gone from here; another file at its journal name is not it.
                            if fsx::real_name(&dirs[i].join(&said[i])).is_some() {
                                renamed_since.insert(i, None);
                            }
                            continue;
                        }
                        Some([n]) if batch_name(it, &said[i], n) => {
                            cur[i] = n.clone();
                            found[i] = Some(n.clone());
                            continue;
                        }
                        Some([n]) => {
                            renamed_since.insert(i, Some(n.clone()));
                            continue;
                        }
                        Some(_) => {}
                    }
                }
            }
            // By name, case-exact (a case-only rename leaves the old spelling "existing").
            let here = |c: &str| fsx::real_name(&dirs[i].join(c)).as_deref() == Some(c);
            if exact && here(&cur[i]) {
                found[i] = Some(cur[i].clone());
                continue;
            }
            let mut present: Vec<&String> = [Some(&it.from), Some(&it.to), it.temp.as_ref()].into_iter().flatten().filter(|n| here(n)).collect();
            present.dedup();
            match present.as_slice() {
                [] => {}
                [n] if names[&k][&fold(n)].iter().all(|&o| o == i) => {
                    cur[i] = (*n).clone();
                    found[i] = Some((*n).clone());
                }
                _ => {
                    unsure.insert(i);
                }
            }
        }
    }
    Located { found, failed, unsure, orphaned, renamed_since, said, exact }
}

fn by_id(v: Vec<(String, u128)>) -> HashMap<u128, Vec<String>> {
    let mut m: HashMap<u128, Vec<String>> = HashMap::new();
    for (n, id) in v {
        m.entry(id).or_default().push(n);
    }
    m
}

/// Finish (`finish`) or roll back an unfinished batch.
pub fn recover(j: &Journal, id: &str, finish: bool, mover: &mut dyn Mover, progress: &mut dyn FnMut(usize, usize)) -> Result<Report, String> {
    recovery(j, id, Want::Finish(finish), false, None, mover, progress).map(|r| r.0)
}

/// The names an interrupted batch ends with (`recover_to`), named by that end state: for
/// an interrupted undo, "roll back" puts the NEW names back, which "back to how it was" would
/// hide from a caller who wants the old ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    OldNames,
    NewNames,
}

/// What a recovery is asked for: the window's Finish or Roll back, or an end state.
#[derive(Clone, Copy)]
enum Want {
    Finish(bool),
    Names(End),
}

/// Recover interrupted batch `id` so its items end with their old or new names, whatever it was
/// doing when it was cut short: a rename (old names: roll back; new names: finish) or an undo
/// (old names: finish; new names: roll back). Decided after the batch is claimed and read, so it
/// is the batch as it is then. Also says which it was: true for an undo.
pub fn recover_to(j: &Journal, id: &str, end: End, mover: &mut dyn Mover, progress: &mut dyn FnMut(usize, usize)) -> Result<(Report, bool), String> {
    recovery(j, id, Want::Names(end), false, None, mover, progress)
}

/// Finish an unfinished batch and give up on the items it cannot reach: they keep
/// whatever names they have, are no longer this batch's to undo, and the batch is closed, so
/// the question is not asked again and older batches over them are not blocked by it. They are
/// recorded as given up on, at their last known names: History shows them, and an older
/// batch's Undo leaves its items alone that names alone cannot tell from them.
/// `asked`: what the question the user answered said was waiting (not the journal's,
/// which another window may have changed since).
pub fn give_up(j: &Journal, id: &str, asked: Option<&Waiting>, mover: &mut dyn Mover, progress: &mut dyn FnMut(usize, usize)) -> Result<Report, String> {
    recovery(j, id, Want::Finish(true), true, asked, mover, progress).map(|r| r.0)
}

fn recovery(j: &Journal, id: &str, want: Want, give_up: bool, asked: Option<&Waiting>, mover: &mut dyn Mover, progress: &mut dyn FnMut(usize, usize)) -> Result<(Report, bool), String> {
    // Claimed before the batch is read: a second recoverer (the window's start dialog
    // while the command line recovers, two command lines) is busy, and changes nothing. The log
    // held by a run of an older build is busy too.
    let gone = "The interrupted batch is no longer in the journal";
    let _claim = take(j, id, "Another VibeRename is finishing or rolling back this rename right now, so nothing was changed", gone, "Nothing was changed")?;
    if j.log_held(id) {
        return Err("Another VibeRename is renaming these items right now, so nothing was changed".into());
    }
    let mut b = j.load(id).ok_or(gone)?;
    if !b.unfinished() {
        return Err("This batch is not unfinished".into());
    }
    let undoing = b.state == State::Undoing;
    let finish = match want {
        Want::Finish(f) => f,
        Want::Names(End::OldNames) => undoing,
        Want::Names(End::NewNames) => !undoing,
    };
    let Located { mut found, failed: failed_before, unsure, mut orphaned, renamed_since, said, exact } = locate(j, &b);
    // A folder the batch renamed in that is not that folder now, or on another drive at
    // the same letter: its items are left alone, as under a batch folder that was not
    // found, and are not reached (below).
    // A root that does not answer (a drive with file ids unplugged) is away, said as such; only a
    // folder there that is another one is Changed. Its items are left alone either way.
    let root_off = root_changed(&b);
    let changed = root_off.filter(|r| !unanswered(&r.dir)).map(|r| r.dir.display().to_string());
    let away = away_volumes(&b);
    let off: Vec<bool> = b.items.iter().map(|it| root_off.is_some() || away.contains_key(&volume_key(&it.dir))).collect();
    for (i, f) in found.iter_mut().enumerate() {
        if off[i] {
            *f = None;
            orphaned.insert(i);
        }
    }
    let mut missing = Vec::new();
    let mut cur: Vec<String> = Vec::with_capacity(found.len());
    for (i, f) in found.iter().enumerate() {
        // Given up on before (an undo of a batch with such items, cut short): no run moves
        // it, and it keeps its word.
        if b.items[i].given_up {
            cur.push(said[i].clone());
            continue;
        }
        match f {
            Some(n) => cur.push(n.clone()),
            None => {
                // Left where it is; the batch keeps the journal's last word for it.
                missing.push(i);
                cur.push(said[i].clone());
            }
        }
    }
    let renaming = b.state == State::Running;
    // Give up gives up on what the question said was waiting, no more (it gave up on
    // whatever was out of reach at the click, the 500 renamed before with 5 out of reach the
    // first time, say, with the whole share down the second). More out of reach now than then:
    // nothing is done, and the question is asked again with the new number. What the question
    // said is what the window showed, not the journal's word now: another window may have asked
    // again since, with more ("the 5 items" gave up on 505).
    if give_up {
        let pre = dirs_now(&b.items, &cur);
        let now: Vec<usize> = missing.iter().copied().filter(|&i| (off[i] || unanswered(&pre[i])) && (renaming || said[i] != b.items[i].from)).collect();
        let grown = match asked {
            Some(w) if !w.items.is_empty() => {
                let asked: HashSet<usize> = w.items.iter().copied().collect();
                now.iter().any(|i| !asked.contains(i))
            }
            // Saved by the build before the items were kept: by how many.
            Some(w) => now.len() > w.n,
            None => !now.is_empty(),
        };
        if grown {
            let (why, at) = reach_of(&b.items[now[0]], &pre[now[0]], &away, changed.as_deref());
            b.waiting = Some(Waiting { why, at, n: now.len(), items: now.clone() });
            j.save(&b).map_err(|e| format!("Nothing was changed: the journal could not be written ({e})"))?;
            return Ok((Report { batch: Some(b.id.clone()), still: now.len(), again: true, ask_again: Some(Box::new(b)), ..Report::default() }, undoing));
        }
    }
    // Finishing a rename: the new names, except for items that had failed already (they go
    // home). Rolling a rename back: the old names. Finishing an undo: the old names. Rolling an
    // undo back: the new names again, for the items the rename had renamed.
    if renaming {
        for (i, why) in failed_before {
            b.failed.entry(i).or_insert(why);
        }
    }
    let left: HashSet<usize> = missing.iter().copied().collect();
    let mut want: Vec<(usize, String)> = b
        .items
        .iter()
        .enumerate()
        .filter(|(i, it)| !left.contains(i) && !it.given_up)
        .map(|(i, it)| {
            let to_new = match (renaming, finish) {
                (true, true) => !b.failed.contains_key(&i),
                (true, false) | (false, true) => false,
                (false, false) => b.done.get(i).copied().unwrap_or(false),
            };
            (i, if to_new { it.to.clone() } else { it.from.clone() })
        })
        .collect();
    // An item left where it is keeps its journal word, which may not hold it: if this run is
    // cut short too, the next recovery must not take that word, in any session.
    let mut failed = run_moves(j, &mut b, &mut cur, &want, missing.is_empty(), mover, progress).map_err(|e| format!("Nothing was changed: {e}"))?;
    // Putting an earlier failure back at its old name settles the journal. The user
    // still asked for the new name, so the report must count it among the exceptions.
    if renaming && finish {
        for (i, target) in &mut want {
            if let Some(why) = b.failed.get(i) && cur[*i] == *target {
                target.clone_from(&b.items[*i].to);
                failed.entry(*i).or_insert_with(|| why.clone());
            }
        }
    }
    let mut r = report(&b, &cur, &want, &failed);
    // A file we located but could not rename (for example, one in use) can still
    // be undone later. Only items we actually tried belong to this decision.
    let retry_undo = undoing && finish && want.iter().any(|(i, name)| cur[*i] != *name);
    let dirs = dirs_now(&b.items, &cur);
    // An undo's item whose folder does not answer (a drive unplugged, a share down) is not
    // settled: closing the batch, or giving the item its old name in the journal, would lose its
    // undo for good. As `undo` does, it keeps the journal's word and the batch
    // stays Done for a later Undo. So does one under a folder that is not the batch's now, or on
    // another drive at the same letter: `undo` refuses those too. One the journal says
    // is back at its old name already is settled, not still to undo. A rename's item out
    // of reach is not settled either (the batch was closed as Done over items left
    // half-renamed, some in temporary names): it is unreached, whatever its journal word.
    let out_of_reach: HashSet<usize> = missing.iter().copied().filter(|&i| off[i] || unanswered(&dirs[i])).collect();
    let unreached: HashSet<usize> = out_of_reach.iter().copied().filter(|&i| renaming || said[i] != b.items[i].from).collect();
    let reach = |i: usize| reach_of(&b.items[i], &dirs[i], &away, changed.as_deref());
    // Given up on: every item still unreached.
    if give_up {
        r.given_up = unreached.len();
    } else {
        r.still = unreached.len();
    }
    for &i in &missing {
        // Finishing an undo, one out of reach that the journal has at its old name already is
        // settled: not an exception to the finish.
        if !renaming && finish && out_of_reach.contains(&i) && !unreached.contains(&i) {
            continue;
        }
        let (name, why) = if out_of_reach.contains(&i) {
            let (why, at) = reach(i);
            (said[i].as_str(), unreached_words(why, &at))
        } else if let Some(Some(n)) = renamed_since.get(&i) {
            (n.as_str(), "renamed since the interruption; left as it is".into())
        } else if renamed_since.contains_key(&i) {
            (b.items[i].from.as_str(), "renamed or moved since the interruption (another file has its last name now); left as it is".into())
        } else if orphaned.contains(&i) {
            (b.items[i].from.as_str(), "left as it is, as the folder it is in is".into())
        } else if unsure.contains(&i) {
            (b.items[i].from.as_str(), "left as it is: this drive keeps no file ids, so after the interruption it cannot be told apart from another item of the batch; check it in Explorer".into())
        } else {
            (b.items[i].from.as_str(), "not found under any of its names".into())
        };
        r.failed.push((dirs[i].join(name).display().to_string(), why));
    }
    if renaming {
        b.done = b.items.iter().zip(&cur).map(|(it, c)| *c == it.to).collect();
        b.failed.extend(failed);
    }
    b.at = cur;
    // Where the log is not taken at its word (another session: lines may be lost), an unreached
    // item without a file id may not be at its journal word, and a later Undo would go by that
    // name alone: the wrong file where items share names (a swap). The batch stays
    // unfinished then, so the next start asks again, and with the drive back `locate` handles
    // only what is unambiguous. A rename's unreached item has no later Undo that finishes it:
    // the rename stays unfinished whenever one is left. Given up on: closed.
    r.again = !give_up && !unreached.is_empty() && (renaming || !exact && unreached.iter().any(|&i| b.items[i].id.is_none()));
    let waiting = if r.again {
        unreached.iter().min().map(|&i| {
            let (why, at) = reach(i);
            let mut items: Vec<usize> = unreached.iter().copied().collect();
            items.sort_unstable();
            Waiting { why, at, n: unreached.len(), items }
        })
    } else {
        None
    };
    // An item left alone without a file id: its journal word may hold another item's file by
    // now, and Undo goes by names alone there, so Undo must not touch it (the report said
    // "check it in Explorer"). It is given up on: it keeps its last word, so every name it
    // may be under stays on record, and an older batch's Undo leaves those names alone
    // (saved at its old name, it freed that Undo to go by names over it). With an id the word
    // stays: Undo checks the id. So does an item out of reach: an undo's is still to undo,
    // one back at its old name by the journal is settled, a rename's keeps it open.
    for &i in &missing {
        if b.items[i].id.is_none() && !out_of_reach.contains(&i) {
            b.items[i].given_up = true;
        }
    }
    if give_up {
        // Given up on: no longer this batch's to undo, and not blocking an older one, but
        // at the journal's last word for them, not rewritten to their old names: the names they
        // may be under stay on record, for History and for an older batch's Undo.
        for &i in &unreached {
            b.items[i].given_up = true;
        }
    }
    b.given_up = b.items.iter().any(|it| it.given_up);
    // Everything back at its old name, nothing left where it was and nothing given up on: nothing
    // to undo, and nothing on record would be lost with it.
    let nothing_left = missing.is_empty() && !b.given_up && b.items.iter().zip(&b.at).all(|(it, a)| *a == it.from);
    // Partly undone: an undo that leaves items still to undo while others are back at
    // their old names, by the journal, an item out of reach included. Not an item given
    // up on.
    let back = undone_count(&b) > 0;
    b.state = match (r.again, renaming) {
        (true, true) => State::Running,
        (true, false) => State::Undoing,
        (false, true) => State::Done,
        (false, false) if retry_undo => State::Done,
        // Given up: undone but for what it gave up on, which History counts on its own
        // (with nothing undone too: what is left is given up on, nothing is still to undo).
        (false, false) if give_up => State::Undone,
        (false, false) if finish && unreached.is_empty() => State::Undone,
        (false, false) => State::Done,
    };
    // Kept for a later Undo with part of it undone. A batch given up on has its own flag.
    b.partly = b.state != State::Undone && !renaming && (retry_undo || !unreached.is_empty()) && (b.partly || back);
    b.waiting = waiting;
    // Otherwise the batch stays (History holds the last known names; Undo takes back what it can).
    if b.state == State::Done && nothing_left {
        j.remove(&b.id); // rolled back completely: there is nothing to undo
    } else {
        j.save(&b).map_err(|e| format!("Done, but the journal could not be finished ({e})"))?;
        j.drop_log(&b.id);
    }
    Ok((r, undoing))
}
