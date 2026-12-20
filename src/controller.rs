//! The window's brain. It lives on the UI thread and owns every decision; the .slint files only
//! lay out and draw. Slow work runs on other threads (scans, the preview, the renames) and
//! comes back as messages through one channel: the app wakes the event loop for each, the
//! window tests drain it themselves (`settle`).

use crate::apply::{self, Journal, Report, Summary};
use crate::check::{Dot, Fetched, Local, Release, Rows};
use crate::fsx::names_server;
use crate::portable::Mode;
use crate::preview::{Job, Preview, Status, Worker};
use crate::rules::{self, At, CaseMode, Compiled, DateSource, ExtMode, Place, RemoveMode, Rule, Scope, Spaces, Step};
use crate::scan::{self, Listing, Source, SortKey, ViewOpts, What};
use crate::{AppWindow, CheckDot, CheckRow, HistoryRow, Preset, Prefs, PreviewRow, StepRow, Theme, ToastItem, ToastKind, names::fold, names::shown, fsx, prefs};
use slint::platform::Key;
use slint::{ComponentHandle, Model, ModelNotify, ModelRc, ModelTracker, SharedString, Timer, TimerMode, VecModel, Weak};
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, atomic::AtomicU64, atomic::Ordering};
use std::time::{Duration, Instant};

/// What the controller needs from outside: where to keep things, how to wake the UI thread,
/// and the two calls that leave the window (a native picker, the clipboard).
pub struct Deps {
    pub prefs: prefs::Store<Prefs>,
    pub journal: PathBuf,
    /// VibeRename's own folders (its settings and local data folders): nothing in them is renamed
    /// from the window, as the command line renames nothing there (`preview::keep_own`).
    pub own: Vec<PathBuf>,
    /// Called from any thread when a message is waiting (the app posts a `pump` to the loop).
    pub wake: Arc<dyn Fn() + Send + Sync>,
    pub pick_folder: Box<dyn Fn(Option<PathBuf>) -> Option<PathBuf>>,
    pub copy: Box<dyn Fn(&str) -> bool>,
    /// A web page in the browser (About's link).
    pub open_url: Box<dyn Fn(&str)>,
    /// The install check's offline half, on its worker: this copy's files, their signatures and
    /// hashes (`trust::inspect_from`; true: installed, so the uninstaller too).
    pub inspect: Fetcher<bool, Local>,
    /// The install check's online half, on its worker: the release list at a path on the site,
    /// waited for at most `release.wait`. Only `main` hands in the real one (the exe's
    /// `net::fetch_release_list`, in no test build); the tests hand in fakes.
    pub fetch: Fetcher<str, Fetched>,
    /// What the check holds the list to: the app, its version, the list's key, the code signer.
    pub release: Release,
    /// The drive letter of the exe's final path (None on a share): a portable copy keeps the
    /// last folder on that drive as `?:\...`, so it follows the stick to another letter.
    pub exe_drive: Option<char>,
    /// Installed, or portable (settings beside the exe, or in memory on a stick that cannot be
    /// written).
    pub mode: Mode,
}

/// A blocking call the check's worker makes.
pub type Fetcher<A, R> = Arc<dyn Fn(&A) -> R + Send + Sync>;

/// How often the window looks whether a running check has its answer.
const CHECK_POLL_MS: u64 = 50;

/// `fetch` on a thread of its own, waited for at most `deadline` (FETCH_DEADLINE):
/// past it the answer is `TimedOut`, whatever the site or a proxy is doing, and the thread is
/// left to end by itself (the real fetcher's read loop stops at the same deadline, and WinHTTP's
/// own timeouts bound each step); its late answer goes nowhere.
fn fetch_within(fetch: Fetcher<str, Fetched>, path: String, deadline: Duration) -> Fetched {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(fetch(&path));
    });
    match rx.recv_timeout(deadline) {
        Ok(f) => f,
        Err(RecvTimeoutError::Timeout) => Fetched::TimedOut,
        Err(RecvTimeoutError::Disconnected) => Fetched::Failed("the fetch stopped before it answered".into()),
    }
}

enum Msg {
    Scanned { seq: u64, result: Result<(Listing, crate::preview::OwnPlaces), String> },
    /// Dropped or command-line paths, sorted into folders and files on a worker (`seq`: the load).
    Sorted { seq: u64, paths: Vec<PathBuf>, dirs: usize },
    /// A typed folder ending in a blank, as typed when that folder is there, else trimmed
    /// (asked on a worker; `seq`: the load).
    Typed { seq: u64, path: PathBuf },
    Preview(Preview),
    Progress(usize, usize),
    /// A batch asked about again comes with whether it proves itself (`apply::tied`).
    Finished { op: Op, result: Result<Report, String>, history: Vec<Summary>, again_tied: bool },
    History(Vec<Summary>),
    /// The batches cut short at start, each with whether it proves itself (`apply::tied`).
    Recovery(Vec<(apply::Batch, bool)>),
}

#[derive(Clone, Debug)]
enum Op {
    Rename { nouns: (usize, usize) },
    Undo,
    Recover { finish: bool, undo: bool },
}

/// A step and what the card shows of it: the typed text of number fields that do not parse
/// yet (the step does nothing until they do), and why.
#[derive(Clone)]
struct StepState {
    step: Step,
    /// Typed text per slot (1-4) that is not a valid number, with the reason.
    bad: Vec<(i32, String, String)>,
    compiled: Result<Compiled, String>,
}

impl StepState {
    fn new(step: Step) -> StepState {
        let compiled = step.compile();
        StepState { step, bad: Vec::new(), compiled }
    }
    fn recompile(&mut self) {
        self.compiled = self.step.compile();
    }
    fn usable(&self) -> Option<&Compiled> {
        if self.live_bad().next().is_none() { self.compiled.as_ref().ok() } else { None }
    }
    /// The bad slots of fields the step's mode uses. One the card hides in this mode (POS when
    /// Insert is at Start, COUNT when Remove takes digits) plays no part, so it switches nothing
    /// off; its typed text is kept for when the mode that shows it comes back.
    fn live_bad(&self) -> impl Iterator<Item = &(i32, String, String)> {
        self.bad.iter().filter(|b| match (&self.step.rule, b.0) {
            (Rule::Insert { at, .. }, 2) => matches!(at, At::Position),
            (Rule::Remove { mode, .. }, 1) => matches!(mode, RemoveMode::First | RemoveMode::Last | RemoveMode::Range),
            (Rule::Remove { mode, .. }, 2) => matches!(mode, RemoveMode::Range),
            _ => true,
        })
    }
}

/// What the preview list reads its rows from (the model asks only for the rows on screen).
#[derive(Default)]
struct View {
    preview: Option<Arc<Preview>>,
    excluded: HashSet<u32>,
    selected: HashSet<u32>,
    cursor: Option<u32>,
    multi_folder: bool,
}

pub struct PreviewModel {
    view: Rc<RefCell<View>>,
    notify: ModelNotify,
}

impl Model for PreviewModel {
    type Data = PreviewRow;

    fn row_count(&self) -> usize {
        self.view.borrow().preview.as_ref().map_or(0, |p| p.rows.len())
    }

    fn row_data(&self, i: usize) -> Option<PreviewRow> {
        let v = self.view.borrow();
        let p = v.preview.as_ref()?;
        let r = p.rows.get(i)?;
        let l = &p.listing;
        let e = &l.entries[r.entry as usize];
        let folder = if v.multi_folder {
            let rel = &l.folders[e.folder as usize].rel;
            if rel.is_empty() { String::new() } else { format!("{rel}\\") }
        } else {
            String::new()
        };
        let excluded_now = v.excluded.contains(&r.entry);
        // A box just ticked or unticked shows at once; the new name follows with the preview.
        let (status, new) = if excluded_now { (Status::Excluded, e.name.clone()) } else if r.status == Status::Excluded { (Status::Unchanged, e.name.clone()) } else { (r.status, r.new.clone()) };
        let (head, mid, tail) = if matches!(status, Status::Excluded | Status::Unchanged) || excluded_now != (r.status == Status::Excluded) {
            (new.clone(), String::new(), String::new())
        } else {
            let c: Vec<char> = new.chars().collect();
            let h = (r.keep_head as usize).min(c.len());
            let t = (r.keep_tail as usize).min(c.len() - h);
            (c[..h].iter().collect(), c[h..c.len() - t].iter().collect(), c[c.len() - t..].iter().collect())
        };
        let code = match status {
            Status::Ok => 0,
            Status::Unchanged => 1,
            Status::Conflict => 2,
            Status::Invalid => 3,
            Status::Excluded => 4,
            Status::Fallback | Status::Online => 5,
        };
        Some(PreviewRow {
            included: !excluded_now,
            // Names from the disk (and what the steps made of them) as shown: see `shown`.
            folder: shown(&folder).into(),
            name: shown(&e.name).into(),
            new_head: shown(&head).into(),
            new_mid: shown(&mid).into(),
            new_tail: shown(&tail).into(),
            status: code,
            status_text: status.text().into(),
            hint: if status == r.status { shown(&r.hint).into() } else { SharedString::new() },
            is_dir: e.is_dir,
            is_link: e.is_link,
            selected: v.selected.contains(&r.entry),
            cursor: v.cursor == Some(r.entry),
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

struct State {
    prefs: Prefs,
    /// The prefs as this window last loaded or saved them: what it changed since is what a
    /// save takes from it (the rest stays as another instance saved it).
    saved_prefs: Prefs,
    source: Option<Source>,
    listing: Arc<Listing>,
    /// Where the listing's folders and VibeRename's own really are (`preview::own_places`).
    own_places: crate::preview::OwnPlaces,
    load_seq: u64,
    /// The start's reopening of the last folder: one that is gone since stays quiet (its path in
    /// the field, no error), as before it was read on a worker.
    quiet_seq: u64,
    loading: bool,
    load_error: String,
    steps: Vec<StepState>,
    /// Bumped by every preview request; only the newest one's answer lands.
    seq: u64,
    shown_seq: u64,
    anchor: Option<u32>,
    busy: Option<Op>,
    progress: Option<(usize, usize)>,
    toasts: Vec<(i32, String, ToastKind, String, String)>,
    toast_seq: i32,
    /// Toast id -> the batch its Undo button undoes.
    toast_undo: std::collections::HashMap<i32, String>,
    /// Toast id -> the deleted preset (and where it was) its Undo button puts back.
    toast_preset: std::collections::HashMap<i32, (usize, Preset)>,
    /// Each toast's timer (a generation: only the newest timer of a toast acts) and its time.
    /// Behind a dialog a toast is inert (seen, not reachable), so its time does not run out
    /// there and when the dialog closes every toast gets its full time again: a report (a
    /// recovery's above all) is never gone before it can be acted on, nor on screen for a blink.
    toast_time: std::collections::HashMap<i32, (u32, u64)>,
    history: Vec<Summary>,
    history_loaded: bool,
    preset_index: i32,
    /// Unfinished batches still to ask about (oldest first) and the one on screen, each with
    /// whether it proves itself (`apply::tied`, worked out on a worker; true where not asked).
    recovery: Vec<(apply::Batch, bool)>,
    folder_seq: i32,
    steps_seq: i32,
    scroll_seq: i32,
    /// About's install check: its number (an answer for another one does nothing), and while it
    /// runs, where its answer comes from.
    check_seq: u64,
    check_rx: Option<Receiver<(u64, Rows)>>,
}

pub struct App {
    ui: Weak<AppWindow>,
    st: RefCell<State>,
    view: Rc<RefCell<View>>,
    model: Rc<PreviewModel>,
    steps_model: RefCell<Rc<VecModel<StepRow>>>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    wake: Arc<dyn Fn() + Send + Sync>,
    worker: Worker,
    journal: Arc<Journal>,
    store: prefs::Store<Prefs>,
    pick: Box<dyn Fn(Option<PathBuf>) -> Option<PathBuf>>,
    copy: Box<dyn Fn(&str) -> bool>,
    /// Bumped by every load: a scan for an older one stops early.
    scan_seq: Arc<AtomicU64>,
    open_url: Box<dyn Fn(&str)>,
    inspect: Fetcher<bool, Local>,
    fetch: Fetcher<str, Fetched>,
    release: Release,
    check_rows: Rc<VecModel<CheckRow>>,
    check_timer: Timer,
    exe_drive: Option<char>,
    mode: Mode,
    /// VibeRename's own folders (`Deps::own`); none in a read-only portable copy, whose folders
    /// may be links to another place (`portable`) that nothing may be read through, and where
    /// nothing can be renamed anyway.
    own: Vec<PathBuf>,
}

/// What Windows records of any program it runs: said where portable mode is (the chip's tip).
const PORTABLE_TRACE: &str = "Nothing goes to this PC's profile or registry, but Windows still records that a program ran (Prefetch, recent-programs lists).";

fn key_is(text: &str, k: Key) -> bool {
    let c: char = k.into();
    text.chars().eq(std::iter::once(c))
}

/// Make `m` hold `rows` (toasts, keyed by id) by removing, inserting and changing rows, so a row
/// that stays keeps its place in the window: nothing is rebuilt that did not change.
pub fn sync_rows(m: &VecModel<ToastItem>, rows: Vec<ToastItem>) {
    let mut i = m.row_count();
    while i > 0 {
        i -= 1;
        if m.row_data(i).is_some_and(|r| !rows.iter().any(|x| x.id == r.id)) {
            m.remove(i);
        }
    }
    let len = rows.len();
    for (i, row) in rows.into_iter().enumerate() {
        match m.row_data(i) {
            Some(old) if old.id == row.id => {
                if old != row {
                    m.set_row_data(i, row);
                }
            }
            _ => m.insert(i, row),
        }
    }
    // Rows left over when the order changed (an id inserted again further up).
    while m.row_count() > len {
        m.remove(m.row_count() - 1);
    }
}

pub fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", scan::group(n), if n == 1 { one } else { many })
}

/// An Undo (or the recovery of an interrupted one) that could not look at every item:
/// how many are still to undo, and that the rest can be undone later.
fn still_words(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => ". 1 is still to undo: the rename stays in History, so you can undo the rest later.".into(),
        n => format!(". {n} are still to undo: the rename stays in History, so you can undo the rest later."),
    }
}

/// The end of the toast after the recovery of an interrupted undo that could not reach every
/// item. Finished: what `still_words` says. Rolled back: nothing was undone, so only that those
/// were left as they are ("the rest" read as if part of it had been undone). `again`:
/// the undo (or, `!undo`, the rename) stays unfinished, and the next start asks about it
/// again, where it can be given up on.
fn recovered_words(finish: bool, undo: bool, n: usize, again: bool) -> String {
    let left = match n {
        0 => return String::new(),
        1 => ". 1 could not be reached and was left as it is.".to_string(),
        n => format!(". {n} could not be reached and were left as they are."),
    };
    if again {
        let it = if n == 1 { "it" } else { "them" };
        format!("{left} VibeRename asks about this {} again at the next start, and you can give up on {it} then.", if undo { "undo" } else { "rename" })
    } else if finish {
        still_words(n)
    } else {
        format!("{left} The rename stays in History.")
    }
}

/// The end of the toast after giving up on items a recovery could not reach.
fn given_up_words(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => ". Gave up on 1 it could not reach: it keeps the name it has now, and VibeRename will not ask about it again. History keeps the name it last knew for it.".into(),
        n => format!(". Gave up on {n} it could not reach: they keep the names they have now, and VibeRename will not ask about them again. History keeps the names it last knew for them."),
    }
}

/// The recovery question for batch `b`. One that a recovery kept unfinished for items it could
/// not reach says what it waits for, by name, and what giving up on them means: "was
/// stopped while undoing" is not what is in the way then. It goes by what that recovery found:
/// a look at the drive here would freeze the start while a share does not answer.
fn recovery_body(b: &apply::Batch) -> String {
    let n = plural(b.items.len(), "item", "items");
    let undoing = b.state == apply::State::Undoing;
    let Some(w) = &b.waiting else {
        return if undoing {
            format!(
                "VibeRename was stopped while undoing a rename of {n} in {} ({}). Some items may still have their new names, some their old ones, and a few a temporary name. Finish the undo, or roll it back to the new names?",
                b.folder,
                when(b.time)
            )
        } else {
            format!(
                "VibeRename was stopped while renaming {n} in {} ({}). Some may have their new names, some their old ones, and a few a temporary name. Finish the rename, or roll back to the old names?",
                b.folder,
                when(b.time)
            )
        };
    };
    let what = if undoing { format!("undoing a rename of {n}") } else { format!("renaming {n}") };
    let waits = match w.why {
        apply::Reach::Away => format!("it is waiting for {}, which could not be reached when it last looked (is the drive unplugged or the network share down?)", w.at),
        // A share is called one.
        apply::Reach::Other => {
            let what = if apply::is_share(&w.at) { "share" } else { "drive" };
            format!("it is waiting for the {what} this rename was made on: when it last looked, {} was a different {what}", w.at)
        }
        apply::Reach::Changed => format!("it is waiting for {}, which was not the folder this rename was made in when it last looked (replaced, moved or not readable)", w.at),
    };
    let back = if undoing { "With it back, finish the undo, or roll it back to the new names." } else { "With it back, finish the rename, or roll back to the old names." };
    // What giving up costs, before the click: a temporary name may stay, and Undo is gone.
    let them = if w.n == 1 {
        "the 1 item it could not reach: it stays under the name it has now (which may be a temporary name), VibeRename can no longer undo it, and it will not ask about it again".to_string()
    } else {
        format!(
            "the {} items it could not reach: they stay under the names they have now (a few may be temporary names), VibeRename can no longer undo them, and it will not ask about them again",
            scan::group(w.n)
        )
    };
    let rest = if undoing { "The rest is undone." } else { "The rest gets its new names." };
    format!("VibeRename has not finished {what} in {} ({}): {waits}. {back} Or give up on {them}. {rest}", b.folder, when(b.time))
}

/// A History row's count: what the rename renamed, or, for a batch with items given up on,
/// what it renamed or undid and how many were given up on.
fn history_count(s: &Summary) -> String {
    if s.given_up == 0 {
        return format!("{} renamed", nouns(s.files, s.folders));
    }
    let gave = format!("{} given up", scan::group(s.given_up));
    match (s.undone, s.back, s.files + s.folders) {
        (true, 0, _) | (false, _, 0) => format!("{} given up", plural(s.given_up, "item", "items")),
        (true, back, _) => format!("{} undone, {gave}", plural(back, "item", "items")),
        (false, _, _) => format!("{} renamed, {gave}", nouns(s.files, s.folders)),
    }
}

/// A History row's state word, shown in place of its Undo button. A batch with items given up on
/// and nothing left to undo says "Given up" (it read as an undoable rename, with nothing
/// to undo); "Partly undone" when part of it was undone.
fn history_state(s: &Summary) -> &'static str {
    if s.partly {
        "Partly undone"
    } else if s.given_up > 0 && (s.undone || !s.left) {
        "Given up"
    } else if s.undone {
        "Undone"
    } else {
        ""
    }
}

/// A History row's tooltip: why it can or cannot be undone, then the last known names of the
/// items given up on, so they can be found later (they were in one toast only).
fn history_why(s: &Summary) -> String {
    let why = s.blocked.clone().unwrap_or_else(|| "Rename these back".into());
    if s.given_up == 0 {
        return why;
    }
    let mut names = s.given_up_at.iter().map(|n| shown(n)).collect::<Vec<_>>().join(", ");
    if s.given_up > s.given_up_at.len() {
        names.push_str(&format!(" and {} more", scan::group(s.given_up - s.given_up_at.len())));
    }
    format!("{why}. Last known names of the ones given up on: {names}")
}

/// The batch the toolbar's Undo and Ctrl+Z are about: the newest with something left to undo
/// (a batch given up on with nothing left, newest, switched them off for older ones).
fn undo_pick(history: &[Summary]) -> Option<&Summary> {
    history.iter().find(|s| !s.undone && s.left)
}

/// A portable copy's journal can be written by anyone who had the copy (a stick): a batch there
/// that VibeRename cannot tie to this PC (`apply::tied`) is shown with where its items really are,
/// and is acted on only when it is picked by hand (History's Undo, the question's buttons), never
/// by the toolbar's Undo or Ctrl+Z.
fn untied_words(places: &[PathBuf]) -> String {
    let mut at: Vec<String> = places.iter().take(3).map(|p| shown(&p.display().to_string())).collect();
    if places.len() > 3 {
        at.push(format!("and {} more", scan::group(places.len() - 3)));
    }
    format!("VibeRename cannot tell whether this rename was made on this PC. It was found in VibeRename-data beside the exe, and its items are in {}.", at.join(", "))
}

/// "380 files", "2 folders and 5 files".
fn nouns(files: usize, folders: usize) -> String {
    match (files, folders) {
        (f, 0) => plural(f, "file", "files"),
        (0, d) => plural(d, "folder", "folders"),
        (f, d) => format!("{} and {}", plural(d, "folder", "folders"), plural(f, "file", "files")),
    }
}

/// What the window makes of a rename's outcome: the items left out as changed since the preview
/// join the failures; a journal that could not be finished after the renames
/// (`Report::unfinished`) is the error it has always been, the same words, so the toast offers no
/// Undo, and the batch stays unfinished on disk for the next start.
fn renamed(r: Result<Report, String>, stale: Vec<(String, String)>) -> Result<Report, String> {
    let mut report = r?;
    if let Some(e) = report.unfinished.take() {
        return Err(e);
    }
    report.failed.extend(stale);
    Ok(report)
}

/// The place a source names (the status bar's right side, and History's place for a batch): the
/// folder, or the items and where they came from. The command line's plans use it too, so a batch
/// renamed from there reads the same in History (src/cli.rs).
pub fn source_label(source: Option<&Source>, l: &Listing) -> String {
    match source {
        Some(Source::Folder { path, .. }) => fsx::normalize(path).display().to_string(),
        Some(Source::Items(_)) => {
            let n = l.source_count();
            match l.folders.as_slice() {
                [one] => format!("{} in {}", plural(n, "dropped item", "dropped items"), one.path.display()),
                _ => format!("{} from {} folders", plural(n, "dropped item", "dropped items"), l.folders.len()),
            }
        }
        None => String::new(),
    }
}

fn when(unix: u64) -> String {
    let ft = unix * 10_000_000 + 116_444_736_000_000_000;
    match fsx::local_stamp(ft) {
        Some(s) => s.format("YYYY-MM-DD hh:mm"),
        None => String::new(),
    }
}

impl App {
    pub fn new(ui: &AppWindow, deps: Deps) -> Rc<App> {
        let (tx, rx) = channel();
        let wtx = tx.clone();
        let wake = deps.wake.clone();
        let worker = Worker::new(move |p| {
            let _ = wtx.send(Msg::Preview(p));
            wake();
        });
        let view: Rc<RefCell<View>> = Rc::default();
        let model = Rc::new(PreviewModel { view: view.clone(), notify: ModelNotify::default() });
        let prefs = deps.prefs.load();
        let app = Rc::new(App {
            ui: ui.as_weak(),
            st: RefCell::new(State {
                steps: prefs.steps.iter().cloned().map(StepState::new).collect(),
                saved_prefs: prefs.clone(),
                prefs,
                source: None,
                listing: Arc::new(Listing::default()),
                own_places: Default::default(),
                load_seq: 0,
                quiet_seq: 0,
                loading: false,
                load_error: String::new(),
                seq: 0,
                shown_seq: 0,
                anchor: None,
                busy: None,
                progress: None,
                toasts: Vec::new(),
                toast_seq: 0,
                toast_undo: Default::default(),
                toast_preset: Default::default(),
                toast_time: Default::default(),
                history: Vec::new(),
                history_loaded: true,
                preset_index: -1,
                recovery: Vec::new(),
                folder_seq: 0,
                steps_seq: 0,
                scroll_seq: 0,
                check_seq: 0,
                check_rx: None,
            }),
            view,
            model,
            steps_model: RefCell::new(Rc::new(VecModel::default())),
            tx,
            rx,
            wake: deps.wake,
            worker,
            // Overlaps between batches judged by the folders the paths reach. A read-only portable
            // copy renames nothing, so it keeps no journal at all: even reading one opens its files
            // (whether a batch runs), and its folder may lead elsewhere through a link. A portable
            // copy opens each journal file as itself, so a link planted in the folder is never read
            // through; an installed copy reads by path as 0.2.5 did.
            journal: Arc::new(if matches!(deps.mode, Mode::ReadOnly { .. }) {
                Journal::held(deps.journal, None)
            } else {
                Journal::new(deps.journal).with_canon(crate::cli::window_canonical_batch).as_itself(matches!(deps.mode, Mode::Portable { .. }))
            }),
            store: deps.prefs,
            pick: deps.pick_folder,
            copy: deps.copy,
            scan_seq: Arc::new(AtomicU64::new(0)),
            open_url: deps.open_url,
            inspect: deps.inspect,
            fetch: deps.fetch,
            release: deps.release,
            check_rows: Rc::new(VecModel::default()),
            check_timer: Timer::default(),
            exe_drive: deps.exe_drive,
            own: if matches!(deps.mode, Mode::ReadOnly { .. }) { Vec::new() } else { deps.own },
            mode: deps.mode,
        });
        ui.set_check_rows(ModelRc::from(app.check_rows.clone()));
        app.show_rows(&Rows::idle());
        let bits = if cfg!(target_pointer_width = "64") { "64-bit" } else { "32-bit" };
        let how = if app.mode.portable() { "portable" } else { "installed for you" };
        ui.set_about_line(format!("version {} · {bits} · {how}", crate::VERSION).into());
        // The Portable chip and its tip: where the settings and the journal are, and what Windows
        // still records.
        ui.set_portable(app.mode.portable());
        let data = app.mode.dir().map(|d| d.join(crate::portable::DATA).to_string_lossy().into_owned()).unwrap_or_default();
        ui.set_portable_tip(
            match &app.mode {
                Mode::Portable { .. } => format!("Settings and the undo journal are kept in {data}. {PORTABLE_TRACE}"),
                // A link is named as the reason (the folder itself may well be writable): its store
                // reads nothing (`lib::window_store` gives it one with no file), so the folder that
                // is the link is looked up only then.
                Mode::ReadOnly { dir } => {
                    let link = if app.store.path().as_os_str().is_empty() { crate::portable::data_link(dir) } else { None };
                    let why = link.map_or_else(|| format!("{data} cannot be written"), |l| format!("{} is a link to another place, which this copy cannot use, so its saved settings were not read", l.display()));
                    format!("{why}: settings are kept until VibeRename closes, and nothing can be renamed, because Undo needs its journal there. {PORTABLE_TRACE}")
                }
                Mode::Installed => String::new(),
            }
            .into(),
        );
        app.wire(ui);
        app
    }

    fn ui(&self) -> Option<AppWindow> {
        self.ui.upgrade()
    }

    // ---------- start ----------

    /// The first screen: remembered settings and steps, the last folder, and any rename that
    /// was cut short.
    pub fn boot(self: &Rc<Self>) {
        let (folder, subfolders) = {
            let st = self.st.borrow();
            (st.prefs.folder.as_deref().and_then(|f| self.resolve_folder(f)), st.prefs.subfolders)
        };
        // A portable copy's prefs.json is on the stick, where whoever had it could write: a last
        // folder on a network share is not opened at start, which would sign in to that server
        // before any click. The person opens it again when it is theirs.
        let (folder, share) = match folder {
            Some(f) if self.mode.portable() && names_server(&f) => (None, Some(f)),
            f => (f, None),
        };
        self.push_steps(true);
        self.push_presets();
        self.push_view();
        // Read on a worker like any load (a share that does not answer would freeze the start).
        if let Some(f) = folder.filter(|f| !f.as_os_str().is_empty()) {
            self.load(Source::Folder { path: f, subfolders });
            let mut st = self.st.borrow_mut();
            st.quiet_seq = st.load_seq;
        }
        if let Some(f) = share {
            self.toast(format!("The last folder, {}, is on a network share, so this portable copy did not open it at start. Open it again if it is yours.", f.display()), ToastKind::Info);
        }
        // Batches cut short, then the history. One that cannot be read is said, never guessed.
        let (open, bad) = self.journal.at_start();
        if bad > 0 {
            self.toast(format!("{} in the journal could not be read: left as they are, and History and recovery go without them", plural(bad, "saved rename", "saved renames")), ToastKind::Error);
        }
        self.refresh_history(open);
        self.push_status();
        // A read-only copy writes nothing, so it promises no file either.
        let read_only = self.store.is_memory_only();
        if self.store.broken() && read_only {
            self.toast("prefs.json could not be read: the settings are back to their defaults", ToastKind::Error);
        } else if self.store.broken() {
            self.toast("prefs.json could not be read: the settings are back to their defaults, and the old file will be kept as prefs.json.broken", ToastKind::Error);
        } else if self.store.blind() && read_only {
            self.toast("prefs.json could not be read just now: the settings show their defaults", ToastKind::Error);
        } else if self.store.blind() {
            self.toast("prefs.json could not be read just now: the settings show their defaults, and your changes go into it once it can be read", ToastKind::Error);
        }
        if matches!(self.mode, Mode::ReadOnly { .. }) {
            self.toast("Portable, read-only: settings will not be kept, and nothing can be renamed.", ToastKind::Info);
        }
    }

    /// The last folder as prefs keep it: a portable copy keeps one on its own drive as `?:\...`.
    fn keep_folder(&self, f: &str) -> String {
        if self.mode.portable() { crate::portable::keep_root(f, self.exe_drive) } else { f.to_string() }
    }

    /// A kept folder as a path: `?:\...` on the exe's drive now (None when it has no letter).
    fn resolve_folder(&self, kept: &str) -> Option<PathBuf> {
        if self.mode.portable() { crate::portable::resolve_root(kept, self.exe_drive) } else { Some(PathBuf::from(kept)) }
    }

    /// Items handed over on the command line or dropped on the window: one folder opens it,
    /// anything else is the list itself.
    /// Which of them are folders is asked on a worker ("Reading…" meanwhile): a drop from
    /// a share that does not answer must not freeze the window.
    pub fn open_paths(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if self.st.borrow().busy.is_some() || paths.is_empty() {
            return;
        }
        let seq = self.scan_seq.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut st = self.st.borrow_mut();
            st.load_seq = seq;
            st.loading = true;
            st.load_error.clear();
        }
        self.push_view();
        self.push_status();
        let send = self.send();
        let latest = self.scan_seq.clone();
        std::thread::spawn(move || {
            let mut dirs = 0;
            for p in &paths {
                if latest.load(Ordering::Relaxed) != seq {
                    return; // a newer load took over (its own message ends "Reading…")
                }
                dirs += fsx::is_dir(p) as usize;
            }
            send(Msg::Sorted { seq, paths, dirs });
        });
    }

    /// A drop's or a typed folder's answer from its worker is still to be loaded: it is the newest
    /// load, and no rename or undo started meanwhile (one that did keeps its source and listing;
    /// the answer goes, like a drop while busy).
    fn still_wanted(self: &Rc<Self>, seq: u64) -> bool {
        {
            let mut st = self.st.borrow_mut();
            if seq != st.load_seq {
                return false;
            }
            if st.busy.is_none() {
                return true;
            }
            st.loading = false;
        }
        self.push_view();
        self.push_status();
        false
    }

    fn sorted(self: &Rc<Self>, seq: u64, paths: Vec<PathBuf>, dirs: usize) {
        if !self.still_wanted(seq) {
            return;
        }
        if paths.len() == 1 && dirs == 1 {
            let subfolders = self.st.borrow().prefs.subfolders;
            // As handed over: the scan normalizes (and refuses a path it cannot spell).
            self.load(Source::Folder { path: paths[0].clone(), subfolders });
            return;
        }
        // The list then shows what was dropped: folders, files or both.
        let what = if dirs == 0 { What::Files } else if dirs == paths.len() { What::Folders } else { What::Both };
        self.remember(|p| p.what = what);
        self.push_view();
        self.load(Source::Items(paths));
    }

    // ---------- wiring ----------

    fn wire(self: &Rc<Self>, ui: &AppWindow) {
        ui.set_rows(ModelRc::from(self.model.clone() as Rc<dyn Model<Data = PreviewRow>>));
        let w = Rc::downgrade(self);
        macro_rules! on {
            ($setter:ident, |$a:ident $(, $arg:ident : $t:ty)*| $body:expr) => {{
                let w = w.clone();
                ui.$setter(move |$($arg: $t),*| {
                    if let Some($a) = w.upgrade() {
                        $body
                    }
                });
            }};
        }
        macro_rules! on_ret {
            ($setter:ident, $default:expr, |$a:ident $(, $arg:ident : $t:ty)*| $body:expr) => {{
                let w = w.clone();
                ui.$setter(move |$($arg: $t),*| match w.upgrade() {
                    Some($a) => $body,
                    None => $default,
                });
            }};
        }
        // Closing while a rename, undo or recovery runs would end the process between two items,
        // some under new names, some under temporary ones, with nothing said until the next start:
        // the window stays open, and a toast says why.
        {
            let w = w.clone();
            ui.window().on_close_requested(move || match w.upgrade() {
                Some(a) if !a.may_close() => slint::CloseRequestResponse::KeepWindowShown,
                _ => slint::CloseRequestResponse::HideWindow,
            });
        }
        on!(on_toggle_theme, |a| a.toggle_theme());
        on_ret!(on_copy_text, false, |a, t: SharedString| a.copy_text(&t));
        on!(on_toast_action, |a, id: i32| a.toast_action(id));
        on!(on_toast_dismissed, |a, id: i32| a.dismiss_toast(id));
        on!(on_dialogs_closed, |a| a.dialogs_closed());
        on!(on_check_install, |a| a.check_install());
        on!(on_open_site, |a| (a.open_url)(crate::check::SITE));
        on!(on_folder_accepted, |a, t: SharedString| a.folder_typed(&t));
        on!(on_browse, |a| a.browse());
        on!(on_subfolders_toggled, |a, v: bool| a.set_subfolders(v));
        on!(on_rename, |a| a.rename());
        on!(on_undo, |a| a.undo_last());
        on!(on_open_history, |a| a.open_history());
        on!(on_history_undo, |a, i: i32| a.history_undo(i as usize));
        on!(on_open_options, |a| {
            if let Some(ui) = a.ui() {
                ui.set_options_open(true);
            }
        });
        on!(on_show_hidden_toggled, |a, v: bool| a.set_show_hidden(v));
        on!(on_step_text, |a, i: i32, slot: i32, v: SharedString| a.step_text(i as usize, slot, v.to_string()));
        on!(on_step_option, |a, i: i32, slot: i32, v: i32| a.step_option(i as usize, slot, v));
        on!(on_step_flag, |a, i: i32, slot: i32, v: bool| a.step_flag(i as usize, slot, v));
        on!(on_step_move, |a, i: i32, d: i32| a.step_move(i as usize, d));
        on!(on_step_remove, |a, i: i32| a.step_remove(i as usize));
        on!(on_add_step, |a, k: i32| a.add_step(k as usize));
        on!(on_preset_picked, |a, i: i32| a.preset_picked(i as usize));
        on!(on_preset_save, |a| a.preset_save());
        on!(on_preset_delete, |a| a.preset_delete());
        on!(on_prompt_accepted, |a, t: SharedString| a.prompt_accepted(t.to_string()));
        on!(on_recover_finish, |a| a.recover(true));
        on!(on_recover_roll_back, |a| a.recover(false));
        on!(on_recover_later, |a| a.recover_later());
        on!(on_recover_give_up, |a| a.recover_with(true, true));
        on!(on_what_picked, |a, i: i32| a.set_what(i));
        on!(on_filter_edited, |a, t: SharedString| a.set_filter(t.to_string()));
        on!(on_sort_picked, |a, i: i32| a.set_sort(SortKey::from_index(i), None));
        on!(on_sort_flipped, |a| {
            let (key, desc) = {
                let p = &a.st.borrow().prefs;
                (p.sort, p.descending)
            };
            a.set_sort(key, Some(desc)); // ascending now if it was descending
        });
        on!(on_all_clicked, |a| a.toggle_all());
        on!(on_row_pressed, |a, i: i32, ctrl: bool, shift: bool| a.row_pressed(i as usize, ctrl, shift));
        on!(on_row_check, |a, i: i32| a.row_check(i as usize));
        on_ret!(on_list_key, false, |a, t: SharedString, ctrl: bool, shift: bool, page: i32| a.list_key(&t, ctrl, shift, page.max(1) as usize));
        on_ret!(on_window_key, false, |a, t: SharedString, ctrl: bool, shift: bool| a.window_key(&t, ctrl, shift));
    }

    // ---------- messages ----------

    /// Handle every message waiting (the app calls this when woken).
    pub fn pump(self: &Rc<Self>) {
        while let Ok(m) = self.rx.try_recv() {
            self.handle(m);
        }
    }

    /// Tests: wait until nothing is under way (a scan, the newest preview, a rename) and
    /// everything that came back is on screen.
    pub fn settle(self: &Rc<Self>) {
        let start = Instant::now();
        loop {
            self.pump();
            if !self.working() {
                return;
            }
            match self.rx.recv_timeout(Duration::from_secs(30)) {
                Ok(m) => self.handle(m),
                Err(_) => panic!("still working after {:?}", start.elapsed()),
            }
        }
    }

    fn working(&self) -> bool {
        let st = self.st.borrow();
        st.loading || st.busy.is_some() || st.shown_seq != st.seq || !st.history_loaded
    }

    fn handle(self: &Rc<Self>, m: Msg) {
        match m {
            Msg::Scanned { seq, result } => self.scanned(seq, result),
            Msg::Sorted { seq, paths, dirs } => self.sorted(seq, paths, dirs),
            Msg::Typed { seq, path } => {
                if self.still_wanted(seq) {
                    let subfolders = self.st.borrow().prefs.subfolders;
                    self.load(Source::Folder { path, subfolders });
                }
            }
            Msg::Preview(p) => self.previewed(p),
            Msg::Progress(done, total) => {
                self.st.borrow_mut().progress = Some((done, total));
                self.push_status();
            }
            Msg::Finished { op, result, history, again_tied } => self.finished(op, result, history, again_tied),
            Msg::History(h) => {
                {
                    let mut st = self.st.borrow_mut();
                    st.history = h;
                    st.history_loaded = true;
                }
                self.push_history();
            }
            Msg::Recovery(open) => {
                self.st.borrow_mut().recovery = open;
                self.show_recovery();
            }
        }
    }

    fn send(&self) -> impl Fn(Msg) + Send + 'static {
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        move |m| {
            let _ = tx.send(m);
            wake();
        }
    }

    // ---------- the source ----------

    fn load(self: &Rc<Self>, source: Source) {
        let show_hidden = self.st.borrow().prefs.show_hidden;
        let seq = self.scan_seq.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut st = self.st.borrow_mut();
            st.load_seq = seq;
            st.loading = true;
            st.load_error.clear();
            st.source = Some(source.clone());
        }
        if let Source::Folder { path, .. } = &source {
            self.set_folder_text(&fsx::normalize(path).display().to_string());
        } else {
            self.set_folder_text("");
        }
        self.push_view();
        self.push_status();
        let send = self.send();
        let latest = self.scan_seq.clone();
        let (own, exe_dir) = (self.own.clone(), self.mode.dir().map(Path::to_path_buf));
        std::thread::spawn(move || {
            // Where its folders and VibeRename's own really are, asked here, off the window's thread.
            let result = scan::scan(&source, show_hidden, &|| latest.load(Ordering::Relaxed) != seq).map(|l| {
                let at = crate::preview::own_places(&l, &own, exe_dir.as_deref());
                (l, at)
            });
            send(Msg::Scanned { seq, result });
        });
    }

    fn reload(self: &Rc<Self>) {
        let src = self.st.borrow().source.clone();
        if let Some(s) = src {
            self.load(s);
        }
    }

    fn scanned(self: &Rc<Self>, seq: u64, result: Result<(Listing, crate::preview::OwnPlaces), String>) {
        let mut remember = false;
        {
            let mut st = self.st.borrow_mut();
            if seq != st.load_seq {
                return;
            }
            st.loading = false;
            match result {
                Ok((l, at)) => {
                    st.listing = Arc::new(l);
                    st.own_places = at;
                    st.load_error.clear();
                    // "The last folder" is one that was read (not a typo), as an absolute path.
                    if let Some(Source::Folder { path, .. }) = &st.source {
                        st.prefs.folder = Some(self.keep_folder(&fsx::normalize(path).display().to_string()));
                        remember = true;
                    }
                }
                Err(e) => {
                    st.listing = Arc::new(Listing::default());
                    st.own_places = Default::default();
                    st.source = None;
                    // The last folder, gone since (or its card out): its path stays in the
                    // field, nothing more.
                    if !(seq == st.quiet_seq && scan::quiet_at_start(&e)) {
                        st.load_error = e;
                    }
                }
            }
            st.anchor = None;
        }
        {
            let mut v = self.view.borrow_mut();
            let st = self.st.borrow();
            v.excluded.clear();
            v.selected.clear();
            v.cursor = None;
            v.multi_folder = st.listing.folders.len() > 1;
        }
        if remember {
            self.save_prefs();
        }
        self.kick();
        self.push_view();
        self.push_status();
    }

    fn set_folder_text(&self, t: &str) {
        let seq = {
            let mut st = self.st.borrow_mut();
            st.folder_seq += 1;
            st.folder_seq
        };
        if let Some(ui) = self.ui() {
            ui.set_folder(t.into());
            ui.set_folder_seq(seq);
        }
    }

    /// A typed folder: quotes and blanks around it go. A trailing blank can be part of a folder's
    /// name (the picker and a drop keep it), so a typed one stays when a folder of exactly
    /// that name is there, and goes without a word when not (it was a slip). That is asked on a
    /// worker, "Reading…" meanwhile.
    fn folder_typed(self: &Rc<Self>, t: &str) {
        let trimmed = t.trim().trim_matches('"').trim();
        if trimmed.is_empty() || self.st.borrow().busy.is_some() {
            return;
        }
        // Leading blanks and quotes gone, trailing blanks as typed (inside quotes, if quoted).
        let lead = t.trim_start();
        let kept = if lead.trim_end().starts_with('"') || lead.trim_end().ends_with('"') { lead.trim_end().trim_matches('"').trim_start() } else { lead };
        let subfolders = self.st.borrow().prefs.subfolders;
        if kept == trimmed {
            self.load(Source::Folder { path: PathBuf::from(trimmed), subfolders });
            return;
        }
        let seq = self.scan_seq.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut st = self.st.borrow_mut();
            st.load_seq = seq;
            st.loading = true;
            st.load_error.clear();
        }
        self.push_view();
        self.push_status();
        let (kept, trimmed) = (PathBuf::from(kept), PathBuf::from(trimmed));
        let send = self.send();
        std::thread::spawn(move || {
            let path = if fsx::is_dir(&fsx::normalize(&kept)) { kept } else { trimmed };
            send(Msg::Typed { seq, path });
        });
    }

    fn browse(self: &Rc<Self>) {
        if self.st.borrow().busy.is_some() {
            return;
        }
        // A start folder only on a fixed local drive: the picker opened on a share that does not
        // answer froze the window.
        let start = match &self.st.borrow().source {
            Some(Source::Folder { path, .. }) if fsx::local_fixed(path) => Some(path.clone()),
            _ => None,
        };
        if let Some(p) = (self.pick)(start) {
            let subfolders = self.st.borrow().prefs.subfolders;
            self.load(Source::Folder { path: p, subfolders });
        }
    }

    fn set_subfolders(self: &Rc<Self>, v: bool) {
        self.remember(|p| p.subfolders = v);
        if let Some(ui) = self.ui() {
            ui.set_subfolders(v);
        }
        let src = self.st.borrow().source.clone();
        if let Some(Source::Folder { path, .. }) = src {
            self.load(Source::Folder { path, subfolders: v });
        }
    }

    fn set_show_hidden(self: &Rc<Self>, v: bool) {
        self.remember(|p| p.show_hidden = v);
        if let Some(ui) = self.ui() {
            ui.set_show_hidden(v);
        }
        self.reload();
    }

    // ---------- the view ----------

    fn view_opts(&self) -> ViewOpts {
        let p = &self.st.borrow().prefs;
        ViewOpts { what: p.what, filter: p.filter.clone(), show_hidden: p.show_hidden, sort: p.sort, asc: !p.descending }
    }

    fn set_what(self: &Rc<Self>, i: i32) {
        let what = match i {
            1 => What::Folders,
            2 => What::Both,
            _ => What::Files,
        };
        self.remember(|p| p.what = what);
        self.push_view();
        self.kick();
    }

    fn set_filter(self: &Rc<Self>, t: String) {
        self.remember(|p| p.filter = t);
        self.kick();
    }

    fn set_sort(self: &Rc<Self>, k: SortKey, flip_to_asc: Option<bool>) {
        self.remember(|p| {
            p.sort = k;
            if let Some(asc) = flip_to_asc {
                p.descending = !asc;
            }
        });
        self.push_view();
        self.kick();
    }

    /// Ask for a new preview (the worker drops any older one).
    fn kick(self: &Rc<Self>) {
        let job = {
            let mut st = self.st.borrow_mut();
            st.seq += 1;
            let steps: Vec<Compiled> = st.steps.iter().filter_map(|s| s.usable().cloned()).collect();
            Job { seq: st.seq, listing: st.listing.clone(), view: ViewOpts::default(), excluded: Arc::new(self.view.borrow().excluded.clone()), steps: Arc::new(steps) }
        };
        let job = Job { view: self.view_opts(), ..job };
        self.worker.submit(job);
        self.push_status();
    }

    fn previewed(self: &Rc<Self>, mut p: Preview) {
        {
            let mut st = self.st.borrow_mut();
            if p.seq != st.seq {
                return;
            }
            st.shown_seq = p.seq;
        }
        // VibeRename's own settings, journal and portable file are never renamed from here, as the
        // command line never renames them.
        {
            let st = self.st.borrow();
            let none = crate::preview::OwnPlaces::default();
            let at = if Arc::ptr_eq(&p.listing, &st.listing) { &st.own_places } else { &none };
            crate::preview::keep_own(&mut p, &self.own, self.mode.dir(), at);
        }
        {
            let mut v = self.view.borrow_mut();
            // Selection and cursor keep only rows still listed.
            let listed: HashSet<u32> = p.rows.iter().map(|r| r.entry).collect();
            v.selected.retain(|e| listed.contains(e));
            if v.cursor.is_some_and(|c| !listed.contains(&c)) {
                v.cursor = None;
            }
            v.preview = Some(Arc::new(p));
        }
        self.model.notify.reset();
        self.push_status();
    }

    fn rows(&self) -> Vec<u32> {
        self.view.borrow().preview.as_ref().map(|p| p.rows.iter().map(|r| r.entry).collect()).unwrap_or_default()
    }

    fn entry_at(&self, i: usize) -> Option<u32> {
        self.view.borrow().preview.as_ref().and_then(|p| p.rows.get(i).map(|r| r.entry))
    }

    fn index_of(&self, e: u32) -> Option<usize> {
        self.view.borrow().preview.as_ref().and_then(|p| p.rows.iter().position(|r| r.entry == e))
    }

    // ---------- including and selecting ----------

    /// Ticks land only on the listing on screen: not while busy or reading a new listing, nor
    /// between its arrival and its first preview (the rows shown are the old listing's, and
    /// their entry numbers would mean other files in the new one).
    fn ticks_live(&self) -> bool {
        let st = self.st.borrow();
        st.busy.is_none() && !st.loading && self.view.borrow().preview.as_ref().is_some_and(|p| Arc::ptr_eq(&p.listing, &st.listing))
    }

    fn set_included(self: &Rc<Self>, entries: &[u32], include: bool) {
        {
            let mut v = self.view.borrow_mut();
            for e in entries {
                if include {
                    v.excluded.remove(e);
                } else {
                    v.excluded.insert(*e);
                }
            }
        }
        self.model.notify.reset();
        self.kick();
    }

    fn row_check(self: &Rc<Self>, i: usize) {
        if !self.ticks_live() {
            return;
        }
        let Some(e) = self.entry_at(i) else { return };
        let now = !self.view.borrow().excluded.contains(&e);
        self.set_included(&[e], !now);
    }

    fn toggle_all(self: &Rc<Self>) {
        if !self.ticks_live() {
            return;
        }
        let rows = self.rows();
        let all_in = rows.iter().all(|e| !self.view.borrow().excluded.contains(e));
        self.set_included(&rows, !all_in);
    }

    fn row_pressed(self: &Rc<Self>, i: usize, ctrl: bool, shift: bool) {
        let Some(e) = self.entry_at(i) else { return };
        let anchor = self.st.borrow().anchor.and_then(|a| self.index_of(a));
        {
            let mut v = self.view.borrow_mut();
            if shift {
                let a = anchor.unwrap_or(i);
                let (lo, hi) = (a.min(i), a.max(i));
                if !ctrl {
                    v.selected.clear();
                }
                let rows: Vec<u32> = v.preview.as_ref().map(|p| p.rows[lo..=hi].iter().map(|r| r.entry).collect()).unwrap_or_default();
                v.selected.extend(rows);
            } else if ctrl {
                if !v.selected.remove(&e) {
                    v.selected.insert(e);
                }
            } else {
                v.selected.clear();
                v.selected.insert(e);
            }
            v.cursor = Some(e);
        }
        if !shift {
            self.st.borrow_mut().anchor = Some(e);
        }
        self.model.notify.reset();
    }

    fn list_key(self: &Rc<Self>, t: &str, ctrl: bool, shift: bool, page: usize) -> bool {
        let n = self.rows().len();
        if n == 0 {
            return false;
        }
        if t == " " {
            if !self.ticks_live() {
                return true;
            }
            let (sel, cursor) = {
                let v = self.view.borrow();
                (v.selected.iter().copied().collect::<Vec<u32>>(), v.cursor)
            };
            let targets: Vec<u32> = if !sel.is_empty() { sel } else { cursor.into_iter().collect() };
            if targets.is_empty() {
                return true;
            }
            // All of them included: leave them out; else include them all.
            let all_in = targets.iter().all(|e| !self.view.borrow().excluded.contains(e));
            self.set_included(&targets, !all_in);
            return true;
        }
        if ctrl && (t == "a" || t == "A") {
            let rows = self.rows();
            let mut v = self.view.borrow_mut();
            v.selected = rows.into_iter().collect();
            drop(v);
            self.model.notify.reset();
            return true;
        }
        let cur = self.view.borrow().cursor.and_then(|c| self.index_of(c));
        let target = if key_is(t, Key::DownArrow) {
            cur.map_or(0, |c| (c + 1).min(n - 1))
        } else if key_is(t, Key::UpArrow) {
            cur.map_or(0, |c| c.saturating_sub(1))
        } else if key_is(t, Key::PageDown) {
            cur.map_or(0, |c| (c + page).min(n - 1))
        } else if key_is(t, Key::PageUp) {
            cur.map_or(0, |c| c.saturating_sub(page))
        } else if key_is(t, Key::Home) {
            0
        } else if key_is(t, Key::End) {
            n - 1
        } else {
            return false;
        };
        self.row_pressed(target, false, shift);
        let seq = {
            let mut st = self.st.borrow_mut();
            st.scroll_seq += 1;
            st.scroll_seq
        };
        if let Some(ui) = self.ui() {
            ui.set_cursor_index(target as i32);
            ui.set_scroll_seq(seq);
        }
        true
    }

    fn window_key(self: &Rc<Self>, t: &str, ctrl: bool, _shift: bool) -> bool {
        if ctrl && (t == "z" || t == "Z") {
            self.undo_last();
            return true;
        }
        false
    }

    // ---------- the steps ----------

    fn step_row(i: usize, n: usize, s: &StepState) -> StepRow {
        let num = |v: i64| SharedString::from(v.to_string());
        let mut r = StepRow {
            kind: s.step.rule.kind() as i32,
            title: rules::KINDS[s.step.rule.kind()].into(),
            enabled: s.step.enabled,
            scope: match s.step.scope {
                Scope::Name => 0,
                Scope::Ext => 1,
                Scope::Both => 2,
            },
            fixed_scope: s.step.rule.fixed_scope(),
            first: i == 0,
            last: i + 1 == n,
            ..StepRow::default()
        };
        match &s.step.rule {
            Rule::Replace { find, with, case, regex, all } => {
                r.t1 = find.into();
                r.t2 = with.into();
                r.f1 = *case;
                r.f2 = *regex;
                r.o1 = if *all { 0 } else { 1 };
            }
            Rule::Insert { text, at, pos, from_end } => {
                r.t1 = text.into();
                r.o1 = *at as i32;
                r.t2 = num(*pos as i64);
                r.f1 = *from_end;
            }
            Rule::Remove { mode, count, pos, from_end } => {
                r.o1 = *mode as i32;
                r.t1 = num(*count as i64);
                r.t2 = num(*pos as i64);
                r.f1 = *from_end;
            }
            Rule::Case { mode } => r.o1 = *mode as i32,
            Rule::Number { start, step, digits, at, sep, per_folder } => {
                r.t1 = num(*start);
                r.t2 = num(*step);
                r.t3 = num(*digits as i64);
                r.t4 = sep.into();
                r.o1 = *at as i32;
                r.f1 = *per_folder;
            }
            Rule::Date { source, pattern, at, sep } => {
                r.o1 = *source as i32;
                r.t1 = pattern.into();
                r.o2 = *at as i32;
                r.t2 = sep.into();
            }
            Rule::Cleanup { trim, collapse, spaces, accents, strip } => {
                r.f1 = *trim;
                r.f2 = *collapse;
                r.f3 = *accents;
                r.f4 = *strip;
                r.o1 = *spaces as i32;
            }
            Rule::Extension { mode, text } => {
                r.o1 = *mode as i32;
                r.t1 = text.into();
            }
            Rule::Template { pattern } => r.t1 = pattern.into(),
        }
        // What the user typed stays on screen while it is not a number yet.
        for (slot, typed, _) in &s.bad {
            let t: SharedString = typed.as_str().into();
            match slot {
                1 => r.t1 = t,
                2 => r.t2 = t,
                3 => r.t3 = t,
                _ => r.t4 = t,
            }
        }
        if let Some((slot, _, why)) = s.live_bad().next() {
            r.error = why.as_str().into();
            r.bad = *slot;
        } else if let Err(e) = &s.compiled {
            r.error = e.as_str().into();
            r.bad = 1;
        }
        r
    }

    /// The cards: `rebuild` replaces them all (new cards, fresh fields), else rows update in place.
    fn push_steps(&self, rebuild: bool) {
        let rows: Vec<StepRow> = {
            let st = self.st.borrow();
            let n = st.steps.len();
            st.steps.iter().enumerate().map(|(i, s)| Self::step_row(i, n, s)).collect()
        };
        let Some(ui) = self.ui() else { return };
        if rebuild {
            let m = Rc::new(VecModel::from(rows));
            *self.steps_model.borrow_mut() = m.clone();
            ui.set_steps(ModelRc::from(m));
        } else {
            let m = self.steps_model.borrow().clone();
            for (i, r) in rows.into_iter().enumerate() {
                if i < m.row_count() {
                    if m.row_data(i).as_ref() != Some(&r) {
                        m.set_row_data(i, r);
                    }
                } else {
                    m.push(r);
                }
            }
            while m.row_count() > self.st.borrow().steps.len() {
                m.remove(m.row_count() - 1);
            }
        }
    }

    /// After any change to the steps: remember them, forget which preset they were, preview.
    fn steps_changed(self: &Rc<Self>, rebuild: bool) {
        let was_preset = {
            let mut st = self.st.borrow_mut();
            st.prefs.steps = st.steps.iter().map(|s| s.step.clone()).collect();
            std::mem::replace(&mut st.preset_index, -1) >= 0
        };
        self.save_prefs();
        self.push_steps(rebuild);
        if was_preset {
            self.push_presets();
        }
        self.kick();
    }

    fn with_step(self: &Rc<Self>, i: usize, f: impl FnOnce(&mut StepState)) {
        {
            let mut st = self.st.borrow_mut();
            let Some(s) = st.steps.get_mut(i) else { return };
            f(s);
            s.recompile();
        }
        self.steps_changed(false);
    }

    fn step_text(self: &Rc<Self>, i: usize, slot: i32, v: String) {
        self.with_step(i, |s| {
            s.bad.retain(|b| b.0 != slot);
            let int = |name: &str| -> Result<i64, String> { v.trim().parse::<i64>().map_err(|_| format!("{name} must be a whole number")) };
            let count = |name: &str| -> Result<u32, String> { v.trim().parse::<u32>().map_err(|_| format!("{name} must be a whole number, 0 or more")) };
            let mut bad: Option<String> = None;
            match (&mut s.step.rule, slot) {
                (Rule::Replace { find, .. }, 1) => *find = v.clone(),
                (Rule::Replace { with, .. }, 2) => *with = v.clone(),
                (Rule::Insert { text, .. }, 1) => *text = v.clone(),
                (Rule::Insert { pos, .. }, 2) => match count("The position") {
                    Ok(n) => *pos = n,
                    Err(e) => bad = Some(e),
                },
                (Rule::Remove { count: c, .. }, 1) => match count("How many") {
                    Ok(n) => *c = n,
                    Err(e) => bad = Some(e),
                },
                (Rule::Remove { pos, .. }, 2) => match count("The position") {
                    Ok(n) => *pos = n,
                    Err(e) => bad = Some(e),
                },
                (Rule::Number { start, .. }, 1) => match int("Start") {
                    Ok(n) => *start = n,
                    Err(e) => bad = Some(e),
                },
                (Rule::Number { step, .. }, 2) => match int("Step") {
                    Ok(n) => *step = n,
                    Err(e) => bad = Some(e),
                },
                (Rule::Number { digits, .. }, 3) => match count("Digits") {
                    Ok(n) if n <= 18 => *digits = n,
                    _ => bad = Some("Digits must be a number from 0 to 18".into()),
                },
                (Rule::Number { sep, .. }, 4) => *sep = v.clone(),
                (Rule::Date { pattern, .. }, 1) => *pattern = v.clone(),
                (Rule::Date { sep, .. }, 2) => *sep = v.clone(),
                (Rule::Extension { text, .. }, 1) => *text = v.clone(),
                (Rule::Template { pattern }, 1) => *pattern = v.clone(),
                _ => {}
            }
            if let Some(why) = bad {
                s.bad.push((slot, v.clone(), why));
            }
        });
    }

    fn step_option(self: &Rc<Self>, i: usize, slot: i32, v: i32) {
        self.with_step(i, |s| {
            if slot == 0 {
                s.step.scope = match v {
                    1 => Scope::Ext,
                    2 => Scope::Both,
                    _ => Scope::Name,
                };
                return;
            }
            match (&mut s.step.rule, slot) {
                (Rule::Replace { all, .. }, 1) => *all = v == 0,
                (Rule::Insert { at, .. }, 1) => *at = [At::Start, At::End, At::Position][v.clamp(0, 2) as usize],
                (Rule::Remove { mode, .. }, 1) => {
                    *mode = [RemoveMode::First, RemoveMode::Last, RemoveMode::Range, RemoveMode::Brackets, RemoveMode::Digits, RemoveMode::Symbols][v.clamp(0, 5) as usize]
                }
                (Rule::Case { mode }, 1) => *mode = [CaseMode::Lower, CaseMode::Upper, CaseMode::Title, CaseMode::Sentence][v.clamp(0, 3) as usize],
                (Rule::Number { at, .. }, 1) => *at = [Place::Start, Place::End, Place::Replace][v.clamp(0, 2) as usize],
                (Rule::Date { source, .. }, 1) => *source = [DateSource::Modified, DateSource::Created, DateSource::Taken][v.clamp(0, 2) as usize],
                (Rule::Date { at, .. }, 2) => *at = [Place::Start, Place::End, Place::Replace][v.clamp(0, 2) as usize],
                (Rule::Cleanup { spaces, .. }, 1) => {
                    *spaces = [Spaces::Keep, Spaces::ToUnderscore, Spaces::ToDash, Spaces::ToDot, Spaces::FromUnderscore, Spaces::FromDash, Spaces::FromDot][v.clamp(0, 6) as usize]
                }
                (Rule::Extension { mode, .. }, 1) => *mode = [ExtMode::Set, ExtMode::Lower, ExtMode::Upper, ExtMode::Remove][v.clamp(0, 3) as usize],
                _ => {}
            }
        });
    }

    fn step_flag(self: &Rc<Self>, i: usize, slot: i32, v: bool) {
        self.with_step(i, |s| {
            if slot == 0 {
                s.step.enabled = v;
                return;
            }
            match (&mut s.step.rule, slot) {
                (Rule::Replace { case, .. }, 1) => *case = v,
                (Rule::Replace { regex, .. }, 2) => *regex = v,
                (Rule::Insert { from_end, .. }, 1) | (Rule::Remove { from_end, .. }, 1) => *from_end = v,
                (Rule::Number { per_folder, .. }, 1) => *per_folder = v,
                (Rule::Cleanup { trim, .. }, 1) => *trim = v,
                (Rule::Cleanup { collapse, .. }, 2) => *collapse = v,
                (Rule::Cleanup { accents, .. }, 3) => *accents = v,
                (Rule::Cleanup { strip, .. }, 4) => *strip = v,
                _ => {}
            }
        });
    }

    fn step_move(self: &Rc<Self>, i: usize, d: i32) {
        {
            let mut st = self.st.borrow_mut();
            let j = i as i64 + d as i64;
            if j < 0 || j as usize >= st.steps.len() || i >= st.steps.len() {
                return;
            }
            st.steps.swap(i, j as usize);
        }
        self.steps_changed(true);
    }

    fn step_remove(self: &Rc<Self>, i: usize) {
        {
            let mut st = self.st.borrow_mut();
            if i >= st.steps.len() {
                return;
            }
            st.steps.remove(i);
        }
        self.steps_changed(true);
    }

    fn add_step(self: &Rc<Self>, kind: usize) {
        let seq = {
            let mut st = self.st.borrow_mut();
            st.steps.push(StepState::new(Step::new(kind.min(rules::KINDS.len() - 1))));
            st.steps_seq += 1;
            st.steps_seq
        };
        self.steps_changed(false);
        // The new card is at the end: the column goes there.
        if let Some(ui) = self.ui() {
            ui.set_steps_end_seq(seq);
        }
    }

    // ---------- presets ----------

    fn push_presets(&self) {
        let (names, idx): (Vec<SharedString>, i32) = {
            let st = self.st.borrow();
            (st.prefs.presets.iter().map(|p| SharedString::from(p.name.as_str())).collect(), st.preset_index)
        };
        if let Some(ui) = self.ui() {
            ui.set_presets(ModelRc::new(VecModel::from(names)));
            ui.set_preset_index(idx);
        }
    }

    fn preset_picked(self: &Rc<Self>, i: usize) {
        let Some(p) = self.st.borrow().prefs.presets.get(i).cloned() else { return };
        {
            let mut st = self.st.borrow_mut();
            st.steps = p.steps.into_iter().map(StepState::new).collect();
            st.prefs.steps = st.steps.iter().map(|s| s.step.clone()).collect();
            st.preset_index = i as i32;
        }
        self.save_prefs();
        self.push_steps(true);
        self.push_presets();
        self.kick();
    }

    fn preset_save(self: &Rc<Self>) {
        let name = {
            let st = self.st.borrow();
            usize::try_from(st.preset_index).ok().and_then(|i| st.prefs.presets.get(i)).map(|p| p.name.clone()).unwrap_or_default()
        };
        if let Some(ui) = self.ui() {
            ui.set_prompt_typed(name.into());
            ui.set_prompt_open(true);
        }
    }

    fn prompt_accepted(self: &Rc<Self>, name: String) {
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let replaced = {
            let mut st = self.st.borrow_mut();
            let steps: Vec<Step> = st.steps.iter().map(|s| s.step.clone()).collect();
            let at = st.prefs.presets.iter().position(|p| fold(&p.name) == fold(&name));
            let i = match at {
                Some(i) => {
                    st.prefs.presets[i] = Preset { name: name.clone(), steps };
                    i
                }
                None => {
                    st.prefs.presets.push(Preset { name: name.clone(), steps });
                    st.prefs.presets.len() - 1
                }
            };
            st.preset_index = i as i32;
            at.is_some()
        };
        self.save_prefs();
        self.push_presets();
        if let Some(ui) = self.ui() {
            ui.set_prompt_open(false);
            ui.invoke_focus_list();
        }
        self.toast(if replaced { format!("Preset {name} updated") } else { format!("Saved the steps as {name}") }, ToastKind::Ok);
    }

    fn preset_delete(self: &Rc<Self>) {
        let gone = {
            let mut st = self.st.borrow_mut();
            let Ok(i) = usize::try_from(st.preset_index) else { return };
            if i >= st.prefs.presets.len() {
                return;
            }
            st.preset_index = -1;
            (i, st.prefs.presets.remove(i))
        };
        self.save_prefs();
        self.push_presets();
        // One click deletes, so the toast can put it back.
        let id = self.toast_detail(format!("Deleted the preset {}", gone.1.name), ToastKind::Info, Some(String::new()), String::new());
        self.st.borrow_mut().toast_preset.insert(id, gone);
    }

    /// The toast's Undo after Delete preset: back where it was, unless one of that name was
    /// saved since (then that one stays).
    fn preset_restore(self: &Rc<Self>, at: usize, p: Preset) {
        let name = p.name.clone();
        {
            let mut st = self.st.borrow_mut();
            if st.prefs.presets.iter().any(|x| fold(&x.name) == fold(&name)) {
                drop(st);
                self.toast(format!("A preset called {name} was saved since, so it stays"), ToastKind::Info);
                return;
            }
            let at = at.min(st.prefs.presets.len());
            st.prefs.presets.insert(at, p);
            if st.preset_index >= at as i32 {
                st.preset_index += 1;
            }
        }
        self.save_prefs();
        self.push_presets();
        self.toast(format!("The preset {name} is back"), ToastKind::Ok);
    }

    // ---------- renaming ----------

    fn fresh_preview(&self) -> Option<Arc<Preview>> {
        let st = self.st.borrow();
        if st.shown_seq != st.seq || st.loading {
            return None;
        }
        self.view.borrow().preview.clone()
    }

    fn source_label(&self) -> String {
        let st = self.st.borrow();
        source_label(st.source.as_ref(), &st.listing)
    }

    fn rename(self: &Rc<Self>) {
        if self.st.borrow().busy.is_some() {
            return;
        }
        let Some(p) = self.fresh_preview() else { return };
        if !p.clean() {
            return;
        }
        if matches!(self.mode, Mode::ReadOnly { .. }) {
            self.toast("Portable, read-only: nothing can be renamed, because Undo needs its journal beside the exe.", ToastKind::Info);
            return;
        }
        let l = &p.listing;
        let (renames, seen): (Vec<apply::Rename>, Vec<apply::Seen>) = p
            .rows
            .iter()
            .filter(|r| r.status.renames())
            .map(|r| {
                let e = &l.entries[r.entry as usize];
                (apply::Rename { dir: l.folders[e.folder as usize].path.clone(), from: e.name.clone(), to: r.new.clone(), is_dir: e.is_dir }, apply::Seen { size: e.size, modified: e.modified, id: None })
            })
            .unzip();
        let folders = renames.iter().filter(|r| r.is_dir).count();
        let op = Op::Rename { nouns: (renames.len() - folders, folders) };
        let label = self.source_label();
        let j = self.journal.clone();
        self.run(op, move |progress| {
            // A batch cut short over these items (Later at start) is settled first: a rename over
            // them now could make its recovery rename the wrong files.
            if apply::interrupted_over(&j, &renames) {
                return Err("An interrupted rename of these items must be finished or rolled back first: start VibeRename again to be asked about it".into());
            }
            // The preview is a plan: an item changed since stays out, with its reason.
            let verdicts = apply::changed_since(&renames, &seen);
            let mut stale = Vec::new();
            let mut go = Vec::new();
            for (r, why) in renames.into_iter().zip(verdicts) {
                match why {
                    Some(why) => stale.push((r.dir.join(&r.from).display().to_string(), why)),
                    None => go.push(r),
                }
            }
            renamed(apply::rename(&j, &label, &go, &mut apply::ByHandle::new(), progress), stale)
        });
    }

    /// Whether the window may close now: not while a rename, undo or recovery runs (a toast says
    /// so; the person closes it once that is done).
    pub fn may_close(self: &Rc<Self>) -> bool {
        let verb = match self.st.borrow().busy {
            None => return true,
            Some(Op::Undo) => "undoing",
            Some(Op::Recover { .. }) => "recovering",
            Some(Op::Rename { .. }) => "renaming",
        };
        self.toast(format!("VibeRename is still {verb}: close it when that is done."), ToastKind::Info);
        false
    }

    /// Run a journaled operation on its own thread; `Finished` brings the report back.
    fn run(self: &Rc<Self>, op: Op, work: impl FnOnce(&mut dyn FnMut(usize, usize)) -> Result<Report, String> + Send + 'static) {
        {
            let mut st = self.st.borrow_mut();
            st.busy = Some(op.clone());
            st.progress = Some((0, 0));
        }
        if let Some(ui) = self.ui() {
            ui.set_busy(true);
        }
        self.push_status();
        let send = self.send();
        let j = self.journal.clone();
        let tie = self.mode.portable();
        std::thread::spawn(move || {
            let mut last = Instant::now();
            let mut progress = |done: usize, total: usize| {
                if done == total || last.elapsed() >= Duration::from_millis(50) {
                    last = Instant::now();
                    send(Msg::Progress(done, total));
                }
            };
            let result = work(&mut progress);
            let history = apply::summaries(&j, tie);
            let again_tied = match &result {
                Ok(Report { ask_again: Some(b), .. }) => !tie || apply::tied(b),
                _ => true,
            };
            send(Msg::Finished { op, result, history, again_tied });
        });
    }

    fn finished(self: &Rc<Self>, op: Op, result: Result<Report, String>, history: Vec<Summary>, again_tied: bool) {
        {
            let mut st = self.st.borrow_mut();
            st.busy = None;
            st.progress = None;
            st.history = history;
            st.history_loaded = true;
            // A toast's Undo lives only while its batch can still be undone. A deleted preset's
            // toast has no batch: its Undo stays.
            let st = &mut *st;
            let live = |b: &String| st.history.iter().any(|s| &s.id == b && !s.undone && s.blocked.is_none());
            let dead: Vec<i32> = st.toast_undo.iter().filter(|(id, b)| !st.toast_preset.contains_key(id) && !live(b)).map(|(id, _)| *id).collect();
            for id in dead {
                st.toast_undo.remove(&id);
                if let Some(t) = st.toasts.iter_mut().find(|t| t.0 == id) {
                    t.3.clear();
                }
            }
        }
        self.push_toasts();
        if let Some(ui) = self.ui() {
            ui.set_busy(false);
        }
        self.push_history();
        match result {
            Err(e) => {
                self.toast_detail(e, ToastKind::Error, None, String::new());
            }
            // Give up found more out of reach than the question said: nothing was done,
            // and the question comes back with the new number (below).
            Ok(Report { ask_again: Some(b), .. }) => {
                let n = b.waiting.as_ref().map_or(0, |w| w.n);
                self.st.borrow_mut().recovery.insert(0, (*b, again_tied));
                self.toast(format!("Nothing was changed: more is out of reach now than when VibeRename asked ({}), so it asks again", plural(n, "item", "items")), ToastKind::Info);
            }
            Ok(r) => {
                self.follow_moves(&r);
                self.report_toast(&op, &r);
            }
        }
        if let Op::Recover { .. } = op {
            self.show_recovery();
        }
        self.reload();
        self.push_status();
    }

    /// A dropped list follows its items to their new names.
    fn follow_moves(&self, r: &Report) {
        let mut st = self.st.borrow_mut();
        let Some(Source::Items(paths)) = &mut st.source else { return };
        apply::follow(paths, &r.moved);
    }

    fn report_toast(self: &Rc<Self>, op: &Op, r: &Report) {
        let files = r.ok - r.folders_ok;
        let detail = r.text();
        let short = |list: &[(String, String)]| -> String {
            let mut s: Vec<String> = list
                .iter()
                .take(3)
                .map(|(p, why)| format!("{} ({why})", Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.clone())))
                .collect();
            if list.len() > 3 {
                s.push(format!("and {} more", list.len() - 3));
            }
            s.join(", ")
        };
        match op {
            Op::Rename { nouns: (f, d) } => {
                let undo = r.undo_batch();
                if r.failed.is_empty() {
                    self.toast_detail(format!("Renamed {}", nouns(files, r.folders_ok)), ToastKind::Ok, undo, detail);
                } else {
                    let text = format!("Renamed {} of {}. Not renamed: {}", scan::group(r.ok), nouns(*f, *d), short(&r.failed));
                    self.toast_detail(text, ToastKind::Error, undo, detail);
                }
            }
            Op::Undo => {
                let mut text = format!("Undid the rename of {}", nouns(files, r.folders_ok));
                if r.ok == 0 {
                    text = "Nothing was undone".into();
                }
                let problems: Vec<(String, String)> = r.failed.iter().chain(&r.skipped).cloned().collect();
                if problems.is_empty() {
                    self.toast_detail(text, ToastKind::Ok, None, detail);
                } else {
                    self.toast_detail(format!("{text}. Left as they are: {}{}", short(&problems), still_words(r.still)), ToastKind::Error, None, detail);
                }
            }
            Op::Recover { finish, undo } => {
                let what = match (finish, undo) {
                    (true, false) => "Finished the interrupted rename",
                    (false, false) => "Rolled back the interrupted rename",
                    (true, true) => "Finished the interrupted undo",
                    (false, true) => "Rolled back the interrupted undo",
                };
                if r.failed.is_empty() {
                    self.toast_detail(format!("{what}: {}", nouns(files, r.folders_ok)), ToastKind::Ok, None, detail);
                } else {
                    let end = format!("{}{}", recovered_words(*finish, *undo, r.still, r.again), given_up_words(r.given_up));
                    self.toast_detail(format!("{what}, except: {}{end}", short(&r.failed)), ToastKind::Error, None, detail);
                }
            }
        }
    }

    // ---------- undo and history ----------

    /// The history, and the question about the batches cut short (`open`, from the journal read at
    /// start), with whether each proves itself, which asks their drives: on a worker, so the
    /// window's thread never waits on a drive.
    fn refresh_history(self: &Rc<Self>, open: Vec<apply::Batch>) {
        let send = self.send();
        let j = self.journal.clone();
        let tie = self.mode.portable();
        self.st.borrow_mut().history_loaded = false;
        std::thread::spawn(move || {
            if !open.is_empty() {
                let open = open.into_iter().map(|b| (!tie || apply::tied(&b), b)).map(|(tied, b)| (b, tied)).collect();
                send(Msg::Recovery(open));
            }
            send(Msg::History(apply::summaries(&j, tie)));
        });
    }

    /// The batch Ctrl+Z undoes: the newest one with something left to undo, when it can be undone.
    fn last_undoable(&self) -> Option<Summary> {
        let st = self.st.borrow();
        undo_pick(&st.history).filter(|s| s.blocked.is_none() && !self.untied(s)).cloned()
    }

    /// A portable copy's batch that VibeRename cannot tie to this PC (`untied_words`).
    fn untied(&self, s: &Summary) -> bool {
        self.mode.portable() && !s.tied
    }

    fn undo_last(self: &Rc<Self>) {
        if self.st.borrow().busy.is_some() {
            return;
        }
        if let Some(s) = self.last_undoable() {
            self.undo(s.id);
        }
    }

    fn undo(self: &Rc<Self>, id: String) {
        if self.st.borrow().busy.is_some() {
            return;
        }
        let j = self.journal.clone();
        self.run(Op::Undo, move |progress| apply::undo(&j, &id, &mut apply::ByHandle::new(), progress));
    }

    fn open_history(self: &Rc<Self>) {
        self.push_history();
        if let Some(ui) = self.ui() {
            ui.set_history_open(true);
        }
    }

    fn history_undo(self: &Rc<Self>, i: usize) {
        let s = self.st.borrow().history.get(i).cloned();
        if let Some(s) = s.filter(|s| !s.undone && s.blocked.is_none()) {
            if let Some(ui) = self.ui() {
                ui.set_history_open(false);
            }
            self.undo(s.id);
        }
    }

    fn push_history(&self) {
        let (rows, undo) = {
            let st = self.st.borrow();
            let rows: Vec<HistoryRow> = st
                .history
                .iter()
                .map(|s| HistoryRow {
                    time: when(s.time).into(),
                    // One not tied to this PC by where its items really are, not by its label.
                    folder: if self.untied(s) { shown(&s.places.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")) } else { shown(&s.folder) }.into(),
                    count: history_count(s).into(),
                    state: history_state(s).into(),
                    can_undo: s.blocked.is_none(),
                    why: if self.untied(s) { format!("{} {}", untied_words(&s.places), history_why(s)) } else { history_why(s) }.into(),
                })
                .collect();
            (rows, undo_pick(&st.history).cloned())
        };
        let Some(ui) = self.ui() else { return };
        ui.set_history_rows(ModelRc::new(VecModel::from(rows)));
        match undo {
            Some(s) if s.blocked.is_none() && self.untied(&s) => {
                ui.set_can_undo(false);
                ui.set_undo_tip("Undo: VibeRename cannot tell whether the last rename was made on this PC. History shows where its items are, and can undo it from there".into());
            }
            Some(s) if s.blocked.is_none() => {
                ui.set_can_undo(true);
                ui.set_undo_tip(format!("Undo the last rename (Ctrl+Z): {} in {}", nouns(s.files, s.folders), shown(&s.folder)).into());
            }
            Some(s) => {
                ui.set_can_undo(false);
                ui.set_undo_tip(format!("Undo: {}", s.blocked.unwrap_or_default()).into());
            }
            None => {
                ui.set_can_undo(false);
                ui.set_undo_tip("Nothing to undo yet".into());
            }
        }
    }

    // ---------- recovery ----------

    fn show_recovery(&self) {
        let next = self.st.borrow().recovery.first().cloned();
        let Some(ui) = self.ui() else { return };
        match next {
            Some((b, tied)) => {
                let undoing = b.state == apply::State::Undoing;
                let body = if self.mode.portable() && !tied { format!("{} {}", untied_words(&apply::places(&b)), recovery_body(&b)) } else { recovery_body(&b) };
                ui.set_recovery_body(shown(&body).into());
                ui.set_recovery_finish(if undoing { "Finish undo".into() } else { "Finish".into() });
                ui.set_recovery_give_up(b.waiting.is_some());
                ui.set_recovery_open(true);
            }
            None => ui.set_recovery_open(false),
        }
    }

    fn recover(self: &Rc<Self>, finish: bool) {
        self.recover_with(finish, false);
    }

    /// Finish or roll back the first batch asked about; `give_up`: finish, giving up on what
    /// cannot be reached.
    fn recover_with(self: &Rc<Self>, finish: bool, give_up: bool) {
        if self.st.borrow().busy.is_some() {
            return;
        }
        let b = {
            let mut st = self.st.borrow_mut();
            if st.recovery.is_empty() {
                return;
            }
            st.recovery.remove(0).0
        };
        if let Some(ui) = self.ui() {
            ui.set_recovery_open(false);
        }
        let undo = b.state == apply::State::Undoing;
        let j = self.journal.clone();
        // Giving up is a finish; the report says what was given up. On what the question
        // here said, not what the journal says now.
        self.run(Op::Recover { finish, undo }, move |progress| {
            if give_up { apply::give_up(&j, &b.id, b.waiting.as_ref(), &mut apply::ByHandle::new(), progress) } else { apply::recover(&j, &b.id, finish, &mut apply::ByHandle::new(), progress) }
        });
    }

    fn recover_later(self: &Rc<Self>) {
        self.st.borrow_mut().recovery.clear();
        if let Some(ui) = self.ui() {
            ui.set_recovery_open(false);
            ui.invoke_focus_list();
        }
        self.toast("The interrupted rename waits until the next start", ToastKind::Info);
    }

    // ---------- what the window shows ----------

    fn push_view(&self) {
        let st = self.st.borrow();
        let Some(ui) = self.ui() else { return };
        let p = &st.prefs;
        ui.set_what(match p.what {
            What::Files => 0,
            What::Folders => 1,
            What::Both => 2,
        });
        if ui.get_filter() != p.filter.as_str() {
            ui.set_filter(p.filter.as_str().into());
        }
        ui.set_sort_key(p.sort.index());
        ui.set_sort_asc(!p.descending);
        ui.set_subfolders(p.subfolders);
        ui.set_show_hidden(p.show_hidden);
        ui.set_has_source(st.source.is_some());
        ui.set_loading(st.loading);
        ui.set_error_text(shown(&st.load_error).into());
    }

    fn push_status(&self) {
        let Some(ui) = self.ui() else { return };
        let st = self.st.borrow();
        let v = self.view.borrow();
        let fresh = st.shown_seq == st.seq && !st.loading;
        let p = v.preview.as_ref().filter(|_| st.source.is_some());
        let what = st.prefs.what;
        let noun = |n: usize| match what {
            What::Files => plural(n, "file", "files"),
            What::Folders => plural(n, "folder", "folders"),
            What::Both => plural(n, "item", "items"),
        };
        let mut left = String::new();
        let mut warn = false;
        if let Some((done, total)) = st.progress {
            let verb = match st.busy {
                Some(Op::Undo) => "Undoing",
                Some(Op::Recover { .. }) => "Recovering",
                _ => "Renaming",
            };
            left = if total > 0 { format!("{verb}… {} / {}", scan::group(done), scan::group(total)) } else { format!("{verb}…") };
            ui.set_progress(if total > 0 { done as f32 / total as f32 } else { -1.0 });
        } else {
            ui.set_progress(-2.0);
            if st.loading {
                left = "Reading…".into();
            } else if !st.load_error.is_empty() {
                left = st.load_error.clone();
                warn = true;
            } else if let Some(p) = p {
                let c = &p.counts;
                let mut parts = vec![noun(c.files + c.folders)];
                if c.included < c.files + c.folders {
                    parts.push(format!("{} left out", scan::group(c.files + c.folders - c.included)));
                }
                parts.push(format!("{} will be renamed", scan::group(c.renamed)));
                if c.conflicts > 0 {
                    parts.push(plural(c.conflicts, "conflict", "conflicts"));
                }
                if c.invalid > 0 {
                    parts.push(plural(c.invalid, "invalid name", "invalid names"));
                }
                if c.fallback > 0 {
                    parts.push(format!("{} without a date taken", scan::group(c.fallback)));
                }
                if c.online > 0 {
                    parts.push(format!("{} online-only, not opened", scan::group(c.online)));
                }
                if !st.listing.unreadable.is_empty() {
                    let n = st.listing.unreadable.len();
                    let what = if matches!(st.source, Some(Source::Items(_))) { plural(n, "dropped item", "dropped items") } else { plural(n, "subfolder", "subfolders") };
                    parts.push(format!("{what} could not be read"));
                }
                left = parts.join(" · ");
            }
        }
        if self.mode.portable() && !left.is_empty() {
            left = format!("Portable · {left}");
        }
        ui.set_status_left(shown(&left).into());
        ui.set_status_warn(warn);
        drop(v);
        drop(st);
        ui.set_status_right(shown(&self.source_label()).into());
        // The list's empty states.
        let st = self.st.borrow();
        let v = self.view.borrow();
        let empty = if st.listing.source_count() == 0 {
            "This folder is empty".to_string()
        } else if !st.prefs.filter.trim().is_empty() {
            match what {
                What::Files => "No files match the filter".into(),
                What::Folders => "No folders match the filter".into(),
                What::Both => "Nothing matches the filter".into(),
            }
        } else {
            // Something is there, but not of the kind listed (or hidden).
            let l = &st.listing;
            let shown = |dir: bool| l.entries.iter().any(|e| e.in_source && e.is_dir == dir && (st.prefs.show_hidden || !e.hidden));
            match what {
                What::Files if shown(true) => "No files here, only folders: list Folders or Both".into(),
                What::Folders if shown(false) => "No folders here, only files: list Files or Both".into(),
                _ => "Nothing to list here (hidden items show with Options)".into(),
            }
        };
        ui.set_empty_text(empty.into());
        ui.set_has_source(st.source.is_some());
        ui.set_loading(st.loading);
        ui.set_error_text(shown(&st.load_error).into());
        // Rename N: only a fresh, clean preview.
        let counts = v.preview.as_ref().map(|p| p.counts.clone()).unwrap_or_default();
        let n = counts.renamed;
        ui.set_rename_label(if n > 0 { format!("Rename {}", scan::group(n)).into() } else { "Rename".into() });
        let ok = fresh && st.source.is_some() && v.preview.as_ref().is_some_and(|p| p.clean()) && st.busy.is_none();
        ui.set_can_rename(ok);
        let tip = if st.busy.is_some() {
            "Working…".to_string()
        } else if !fresh {
            "Updating the preview…".into()
        } else if counts.conflicts > 0 || counts.invalid > 0 {
            let mut v = Vec::new();
            if counts.conflicts > 0 {
                v.push(plural(counts.conflicts, "conflict", "conflicts"));
            }
            if counts.invalid > 0 {
                v.push(plural(counts.invalid, "invalid name", "invalid names"));
            }
            format!("Fix {} first", v.join(" and "))
        } else if n == 0 {
            "Nothing to rename yet".into()
        } else {
            format!("Rename {} (Undo puts them back)", noun(n))
        };
        ui.set_rename_tip(tip.into());
        // The include-all box.
        let rows = v.preview.as_ref().map(|p| p.rows.len()).unwrap_or(0);
        let out = v.preview.as_ref().map(|p| p.rows.iter().filter(|r| v.excluded.contains(&r.entry)).count()).unwrap_or(0);
        ui.set_all_state(if rows == 0 || out == rows { 0 } else if out == 0 { 2 } else { 1 });
    }

    // ---------- toasts, prefs, clipboard ----------

    fn push_toasts(&self) {
        let Some(ui) = self.ui() else { return };
        let items: Vec<ToastItem> = self
            .st
            .borrow()
            .toasts
            .iter()
            // Shown without invisible characters; Copy takes the raw words (`detail`).
            .map(|(id, text, kind, action, detail)| ToastItem {
                id: *id,
                text: shown(text).into(),
                kind: *kind,
                action: action.as_str().into(),
                detail: if detail.is_empty() { text.as_str().into() } else { detail.as_str().into() },
            })
            .collect();
        // Changed in place, never replaced: a new model rebuilds every toast, and a screen reader
        // then reads an error toast that stayed out again.
        let model = ui.get_toasts();
        match model.as_any().downcast_ref::<VecModel<ToastItem>>() {
            Some(m) => sync_rows(m, items),
            None => ui.set_toasts(ModelRc::new(VecModel::from(items))),
        }
    }

    pub fn toast(self: &Rc<Self>, text: impl Into<String>, kind: ToastKind) {
        self.toast_detail(text.into(), kind, None, String::new());
    }

    /// A toast; with `undo` it carries an Undo button for that batch, with `detail` its Copy
    /// copies that (the whole list of failures) instead of the text.
    fn toast_detail(self: &Rc<Self>, text: String, kind: ToastKind, undo: Option<String>, detail: String) -> i32 {
        let id = {
            let mut st = self.st.borrow_mut();
            st.toast_seq += 1;
            let id = st.toast_seq;
            let action = if undo.is_some() { "Undo" } else { "" };
            if let Some(b) = undo {
                st.toast_undo.insert(id, b);
            }
            st.toasts.push((id, text, kind, action.into(), detail));
            let n = st.toasts.len();
            if n > 4 {
                let gone: Vec<i32> = st.toasts.drain(..n - 4).map(|t| t.0).collect();
                for g in gone {
                    st.toast_undo.remove(&g);
                    st.toast_preset.remove(&g);
                    st.toast_time.remove(&g);
                }
            }
            id
        };
        self.push_toasts();
        let has_action = self.st.borrow().toast_undo.contains_key(&id);
        let ms = if kind == ToastKind::Error || has_action { 10_000 } else { 4_000 };
        self.arm_toast(id, ms);
        id
    }

    fn arm_toast(self: &Rc<Self>, id: i32, ms: u64) {
        let seq = {
            let mut st = self.st.borrow_mut();
            let t = st.toast_time.entry(id).or_insert((0, ms));
            t.0 += 1;
            t.0
        };
        let me = Rc::downgrade(self);
        Timer::single_shot(Duration::from_millis(ms), move || {
            let Some(a) = me.upgrade() else { return };
            let current = a.st.borrow().toast_time.get(&id).is_some_and(|t| t.0 == seq);
            // Inert behind a dialog: it waits (`dialogs_closed` gives it its time again).
            if current && !a.ui().is_some_and(|ui| ui.get_dialog_open()) {
                a.dismiss_toast(id);
            }
        });
    }

    fn dialogs_closed(self: &Rc<Self>) {
        let all: Vec<(i32, u64)> = self.st.borrow().toast_time.iter().map(|(id, t)| (*id, t.1)).collect();
        for (id, ms) in all {
            self.arm_toast(id, ms);
        }
    }

    fn dismiss_toast(&self, id: i32) {
        {
            let mut st = self.st.borrow_mut();
            st.toasts.retain(|t| t.0 != id);
            st.toast_time.remove(&id);
            st.toast_undo.remove(&id);
            st.toast_preset.remove(&id);
        }
        self.push_toasts();
    }

    fn toast_action(self: &Rc<Self>, id: i32) {
        let batch = self.st.borrow().toast_undo.get(&id).cloned();
        let preset = self.st.borrow_mut().toast_preset.remove(&id);
        self.dismiss_toast(id);
        if let Some((at, p)) = preset {
            self.preset_restore(at, p);
        } else if let Some(b) = batch {
            self.undo(b);
        }
    }

    fn copy_text(self: &Rc<Self>, t: &str) -> bool {
        let ok = (self.copy)(t);
        if !ok {
            self.toast("Could not copy: the clipboard is busy", ToastKind::Error);
        }
        ok
    }

    fn toggle_theme(self: &Rc<Self>) {
        let Some(ui) = self.ui() else { return };
        let theme = ui.global::<Theme>();
        let dark = !theme.get_dark();
        theme.set_dark(dark);
        self.remember(|p| p.theme = Some(if dark { "dark" } else { "light" }.into()));
    }

    // ---------- About's install check ----------

    /// "Check this install": one at a time, on a worker (it reads the files and may go online);
    /// the window looks for the answer every CHECK_POLL_MS meanwhile and goes on. Closing About
    /// leaves it running: the answer lands in the rows, which About shows when it opens again.
    fn check_install(self: &Rc<Self>) {
        let Some(ui) = self.ui() else { return };
        let seq = {
            let mut st = self.st.borrow_mut();
            if st.check_rx.is_some() {
                return;
            }
            st.check_seq += 1;
            st.check_seq
        };
        let (tx, rx) = channel();
        self.st.borrow_mut().check_rx = Some(rx);
        ui.set_checking(true);
        let (inspect, fetch, release) = (self.inspect.clone(), self.fetch.clone(), self.release.clone());
        // Installed: the uninstaller and the command line are checked too. A portable copy has
        // no uninstaller: its exe alone.
        let installed = !self.mode.portable();
        std::thread::spawn(move || {
            let local = inspect(&installed);
            // The exe updated or replaced under this one while it ran: nothing to compare.
            let rows = if local.replaced {
                crate::check::replaced_rows(&release, &local)
            } else {
                let fetched = fetch_within(fetch, crate::check::list_path(release.app), release.wait);
                crate::check::rows(&release, &local, fetched)
            };
            let _ = tx.send((seq, rows));
        });
        let w = Rc::downgrade(self);
        self.check_timer.start(TimerMode::Repeated, Duration::from_millis(CHECK_POLL_MS), move || {
            if let Some(a) = w.upgrade() {
                a.poll_check();
            }
        });
    }

    /// The check's answer, once it is there: the rows, and the button back.
    fn poll_check(&self) {
        let got = {
            let st = self.st.borrow();
            let Some(rx) = st.check_rx.as_ref() else { return };
            match rx.try_recv() {
                Ok((seq, rows)) => Some((seq == st.check_seq).then_some(rows)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Some(Rows::stopped())),
            }
        };
        let Some(rows) = got else { return };
        self.check_timer.stop();
        self.st.borrow_mut().check_rx = None;
        if let Some(rows) = rows {
            self.show_rows(&rows);
        }
        if let Some(ui) = self.ui() {
            ui.set_checking(false);
            ui.set_checked(true);
        }
    }

    fn show_rows(&self, rows: &Rows) {
        let dot = |d: Dot| match d {
            Dot::Idle => CheckDot::Idle,
            Dot::Ok => CheckDot::Ok,
            Dot::Warn => CheckDot::Warn,
            Dot::Danger => CheckDot::Danger,
        };
        let all: Vec<CheckRow> = rows.all().iter().map(|(name, r)| CheckRow { name: (*name).into(), text: r.text.as_str().into(), dot: dot(r.dot) }).collect();
        self.check_rows.set_vec(all);
    }

    fn remember(self: &Rc<Self>, f: impl FnOnce(&mut Prefs)) {
        f(&mut self.st.borrow_mut().prefs);
        self.save_prefs();
    }

    /// Save this window's change since its previous one (`Prefs`' `Merge`: each changed field,
    /// presets one by one). The store keeps it until it is written and puts it onto the file as
    /// read right before each write, so a second instance's presets
    /// and choices survive, a blind start included; nothing is read here. A garbled file
    /// kept aside and replaced since start is told now.
    fn save_prefs(self: &Rc<Self>) {
        let (own, before) = {
            let st = self.st.borrow();
            (st.prefs.clone(), st.saved_prefs.clone())
        };
        self.st.borrow_mut().saved_prefs = own.clone();
        self.store.change(prefs::changed(own, before));
        if self.store.take_kept_aside() {
            self.toast("prefs.json was damaged: it was kept as prefs.json.broken, and the settings were saved afresh", ToastKind::Error);
        }
        // A read-only file planted at the settings' lock name: told once (the changes wait).
        if self.store.take_not_ours() {
            self.toast(prefs::NOT_OURS, ToastKind::Error);
        }
    }

    // ---------- for the tests ----------

    /// The current preview's rows as (name, new name, status text).
    pub fn preview_rows(&self) -> Vec<(String, String, String)> {
        let n = self.model.row_count();
        (0..n)
            .filter_map(|i| self.model.row_data(i))
            .map(|r| (format!("{}{}", r.folder, r.name), format!("{}{}{}", r.new_head, r.new_mid, r.new_tail), r.status_text.to_string()))
            .collect()
    }

    pub fn row(&self, i: usize) -> Option<PreviewRow> {
        self.model.row_data(i)
    }

    pub fn journal_dir(&self) -> PathBuf {
        self.journal.dir().to_path_buf()
    }

    /// Whether the window opens its journal's files as themselves (a portable copy's).
    pub fn journal_reads_as_itself(&self) -> bool {
        self.journal.reads_as_itself()
    }
}
