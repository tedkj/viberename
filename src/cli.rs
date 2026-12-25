//! VibeRename's command line, for scripts and AI agents: `VibeRename-cli.exe <command> [arguments]`
//! (the VibeWare command-line contract, version 2). The console exe (src/cli_main.rs) hands over
//! the arguments and the real services (`Env`) and exits with the code `run` gives back. This file
//! is VibeRename's command table (`APP`), its commands' bodies and its own sentences; the family's
//! core (the vibeware-cli library's `cli_core`) parses the line against the table, makes `help`
//! from it, checks and writes `--out` through the guard, prints the one document and answers a
//! panic. The tests drive it through `execute` with a scratch folder and fake movers.
//!
//! What it never does: no window, dialog or tray, no elevation, no network of its own; of the
//! window's settings (prefs.json) only the presets are written (`presets save` / `delete`, under
//! the lock the window's settings store takes, `store_lock`). Exactly one JSON document
//! goes to stdout (pretty-printed, two spaces, ending in a newline); nothing goes to stderr, a
//! panic included (core's panic hook).
//!
//! Renaming comes as a pair, the window's own engine underneath: `plan` scans, runs the steps
//! and the preview (scan.rs, rules.rs, preview.rs) and saves what it saw, each item's file id
//! with it, under `<local data>\plans`; `apply <id>` carries out exactly that plan once, through
//! the journal (apply.rs), and only if the checks the window makes right before its Rename
//! (`apply::changed_since`, with the file id now) and the preview's clash rule on each folder as
//! it is now (`names::clashes`) find nothing; else it renames nothing. `undo <id>` is the window's
//! Undo of that batch, on the same journal, so either side undoes the other's renames. A batch
//! cut short (an `apply` killed on a timeout) blocks only plans over its own items, `history
//! --all` lists it, and `recover <id> --old-names | --new-names` settles it without the window
//! (the engine's recovery, under the per-batch claim the window takes too).
//!
//! Names and paths go into the JSON exactly as they are: the family's cleaning of invisible and
//! bidirectional characters is for text shown to a person, and a JSON value handed to a program
//! is not that. `error.message` is always a fixed sentence: what the caller typed, what was read
//! from disk and the engine's or Windows' own words go beside it, in `path`, `value`, `detail`,
//! `items`, `state` (and `lossy`).

use crate::apply::{self, Journal, Mover};
use crate::fsx::RenameError;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use crate::cli_core::{self as core, J, PROFILE_OFF_PC};
use crate::cli_guard::{self as guard, AtError, Checked, OwnFolder, Places, Probe, Protected, ReadRefusal, Refusal as PathRefusal, WalkRefusal};
use crate::cli_runs as runs;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use crate::names::{self, Slot, fold};
use crate::preview::{self, Job, Status};
use crate::rules::{self, Counter, Facts, Stamp, Step};
use crate::scan::{self, Listing, Source, SortKey, ViewOpts, What};
use crate::{Prefs, controller, fsx, plan};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The contract's version, in every document.
pub const CONTRACT: u32 = 2;
/// The plan files this build reads: contract 1's (the same form, without `flag`) and its own.
const PLAN_FORMATS: [u32; 2] = [1, 2];
/// The most prefs.json may be when read for presets (read-only, never through the window's
/// store, which reads it uncapped).
const PREFS_CAP: u64 = 4 << 20;
/// Default `--limit`s: items listed by plan, apply, undo, recover and `history <id>`; batches
/// listed by `history`.
const ITEMS_LIMIT: usize = 200;
const BATCHES_LIMIT: usize = 20;
/// The envelope's app word, and the run files' and plans' own.
const APP_NAME: &str = "viberename";
/// The exe as installed, for help's examples.
const EXE: &str = "VibeRename-cli.exe";
/// Plans older than this are removed when a plan is made, and refused when applied.
const PLAN_DAYS: u64 = 30;
/// The most a file read as input may be: `--steps @file`.
const INPUT_CAP: u64 = 1 << 20;
/// The most a plan file may be: the scanner's item limit at 2 KiB an item.
const PLAN_CAP: u64 = scan::MAX_ITEMS as u64 * 2048;
/// A panic's one sentence (`install_panic_hook`).
const BUG: &str = "Something went wrong inside VibeRename; this is a bug.";


/// A detached copy of the companion started with these arguments in this folder.
pub type SpawnFn = dyn Fn(&[OsString], &Path) -> Result<runs::Process, String>;

/// What a run needs from outside: the app's folders (with the dev home the exe applies in a
/// dev-hooks build), what renames on disk, the places the person uses (the path rule's servers)
/// and what is at a checked path.
pub struct Env<'a> {
    /// %APPDATA%\com.tedkj.viberename: prefs.json, read for presets only.
    pub config: PathBuf,
    /// %LOCALAPPDATA%\com.tedkj.viberename: the journal (shared with the window) and the plans.
    pub local_data: PathBuf,
    /// A portable copy's exe folder, where `VibeRename-data` is made right before the first write
    /// (`make_data_root`); None for an installed copy.
    pub portable: Option<PathBuf>,
    /// The other place the window's folders could be (an installed copy's for a portable one, and
    /// the other way round): own folders too, which no output and no rename may go into.
    pub also: Vec<PathBuf>,
    /// What the companion's own mover (`HandleMover`: every rename by handle, relative to folders it
    /// holds) tells around each rename: nothing in the exe (`NoHook`); tests play a locked file, a
    /// kill or a folder swapped mid-run through it. There is no other way to rename here.
    pub hook: &'a mut dyn Hook,
    /// The servers a share path may name: `SavedPlaces` in the exe, a fake in tests.
    pub places: &'a dyn Places,
    /// What is at a checked path now (`cli_guard::probe` in the exe; tests record what is asked).
    pub probe: &'a dyn Fn(&Checked) -> Probe,
    /// `start apply`: a detached copy of this exe (`cli_runs::spawn_detached`; a stand-in in tests).
    pub spawn: &'a SpawnFn,
    /// Whether a process (pid, start) still runs (`cli_runs::process_alive`).
    pub alive: &'a dyn Fn(u32, Option<i64>) -> bool,
    /// How a detached apply asked to stop ends between two items, as a kill would end it
    /// (`std::process::exit` in the exe; tests panic and catch it). It does not return.
    pub halt: &'a dyn Fn(i32),
}

/// VibeRename's remembered places: the servers of the window's last folder (prefs.json
/// `folder`), read read-only through the capped reader, never through the window's store. Read
/// once, when a share path is first checked. A journal batch makes no server known, not even for
/// its own undo and recover. The servers with a drive letter mapped to them are the guard's own
/// (`connected`).
pub struct SavedPlaces {
    pub config: PathBuf,
    read: std::sync::OnceLock<Vec<String>>,
}

impl SavedPlaces {
    pub fn new(config: PathBuf) -> SavedPlaces {
        SavedPlaces { config, read: std::sync::OnceLock::new() }
    }
}

impl Places for SavedPlaces {
    fn remembered(&self) -> Vec<String> {
        self.read.get_or_init(|| saved_servers(&self.config)).clone()
    }
}

/// Why one of the app's own files was not read (`read_own`).
enum Unread {
    /// Not there (the file, or its folder).
    Missing,
    Io(std::io::Error),
    /// Refused: the guard's word (a link, a folder, too big, a folder not held as itself).
    Refused(&'static str),
}

/// One of the app's own files, `name` in the folder `data` (the app's config or local data folder
/// itself) and `parts` below it, read through that folder held as itself (`cli_guard::own_folder`:
/// walked from the drive down, no link taken from `data` on, never made here) and opened as itself
/// by its handle (a link there is not read), at most `cap` bytes.
fn read_own(data: &Path, parts: &[&str], name: &str, cap: u64) -> Result<Vec<u8>, Unread> {
    let folder = match guard::own_folder(data, parts, false) {
        Ok(f) => f,
        Err(WalkRefusal::Missing { .. }) => return Err(Unread::Missing),
        Err(WalkRefusal::Os(c)) => return Err(Unread::Io(std::io::Error::from_raw_os_error(c as i32))),
        Err(r) => return Err(Unread::Refused(r.word())),
    };
    folder.read_capped(name, cap).map_err(|r| match r {
        ReadRefusal::Missing => Unread::Missing,
        ReadRefusal::Io(e) => Unread::Io(e),
        r => Unread::Refused(r.word()),
    })
}

/// The servers of `SavedPlaces`: prefs.json's `folder` (read through its folder held as itself,
/// `read_own`). The journal's batches vouch for no server (not even for their own `undo` and
/// `recover`, which judge every folder as `plan` does): a planted batch file makes no server known.
/// Anything unreadable names none.
pub fn saved_servers(config: &Path) -> Vec<String> {
    #[derive(Deserialize)]
    struct FolderOnly {
        #[serde(default)]
        folder: Option<String>,
    }
    let mut out = Vec::new();
    if let Ok(b) = read_own(config, &[], "prefs.json", PREFS_CAP)
        && let Ok(p) = serde_json::from_slice::<FolderOnly>(&b)
        && let Some(s) = p.folder.as_deref().and_then(guard::server_of)
    {
        out.push(s);
    }
    finish_servers(out)
}

/// The servers found, each once (case-blind).
fn finish_servers(mut out: Vec<String>) -> Vec<String> {
    out.sort_by_key(|s| s.to_lowercase());
    out.dedup_by_key(|s| s.to_lowercase());
    out
}

fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_default()
}

// ---------- the command table (the vibeware-cli library's `cli_core`: the parser, help, the document, --out) ----------
//
// VibeRename's command line is this table, its commands' bodies and its own sentences. The family's
// shared core parses exactly what the table declares, generates `help` from it, checks and writes
// `--out` through the guard, prints the one document and answers a panic. The commands read
// core's parse (`call.parsed()`); `body` dispatches; `Doc` is how the commands build what they
// came to (core's `Failure` inside).

/// VibeRename's own `error.state` words, beyond core's (`core::CORE_STATES`): every word a
/// command here can set, and every word of the run module (`cli_runs`) it hands on.
pub const STATES: &[&str] = &[
    // refusals of the commands here
    "unreadable_name",
    "ambiguous",
    "not_ready",
    "done",
    "interrupted",
    "running",
    "journal",
    "claim_blocked",
    "damaged",
    "not_finished",
    "needs_admin",
    "not_run_file",
    "stopped",
    "unreadable",
    "not_found",
    // a folder walked or held as itself (the guard's `walk` and `own_folder`, `WALK_STATES`): the
    // app's plans and journal folders, and the person's folders at plan, apply, undo and recover
    "network",
    "odd_name",
    "placeholder",
    "too_deep",
    // why a batch cannot be undone (undo, history's `blocked`), and a batch's states
    "interrupted_newer",
    "newer_batch",
    "undone",
    "nothing_left",
    "given_up",
    "away",
    "other_volume",
    "folder_changed",
    "blocked",
    "partly_undone",
    "closed",
    // a background apply's run file (`settle_dead`)
    "ended_outside",
    "ended_after_rename",
    // the run module's (`start apply`, `status`, `stop`, `runs`)
    "cap",
    "gone",
    "moved",
    "record_broken",
    "bad_settle",
    "live_run",
    "lock_broken",
    "slot_broken",
    "not_begun",
    "ended_at_start",
    "not_prepared",
    "not_ours",
    "not_ended",
    "bad_config",
    "place_refused",
    "place_moved",
    "place_unpinned",
    "other_build",
    "bad_name",
    "pending",
    "bad_body",
    "relative_place",
    // VibeRename's own folders are not on this PC (a profile kept on a server): core's word
    PROFILE_OFF_PC,
    // presets save / delete: the window's settings file held by another writer for the whole wait
    "settings_busy",
    // recover --give-up: more items out of reach than the batch said were waiting
    "waiting_grew",
];

/// The most `--exclude`s one plan takes, and the ceiling of every item list's `--limit` (the
/// scanner's own item limit).
const EXCLUDE_MAX: usize = 1000;
const LIMIT_MAX: u64 = scan::MAX_ITEMS as u64;

pub static APP: core::App = core::App {
    name: APP_NAME,
    title: "VibeRename",
    exe: EXE,
    version: crate::VERSION,
    purpose: "Renames many files and folders at once with a stack of steps, with a preview before and an undo after, safe even through a crash. It never replaces a file or folder, and it changes nothing until a plan is applied.",
    internal: BUG,
    servers: "that has no drive letter mapped to it, that VibeRename does not remember from renaming in or opening a folder on it, and that this command line does not name itself (plan's paths, --share)",
    commands: &[PLAN, APPLY, UNDO, RECOVER, HISTORY, PRESETS, START, STATUS, STOP, RUNS, core::HELP, core::VERSION, DETACHED],
    topics: &[core::Topic { name: "steps", purpose: "Every step kind with its fields and worked examples (before and after names), so --steps can be written without guessing.", body: steps_topic }],
    states: STATES,
    // `status <file>` reads a run file by its path (`Call::read_input`).
    reads_files: true,
    notes: &[
        "Renaming is two steps: plan saves exactly what would happen; apply carries out that plan once, and only if every item is still what the plan saw (same name, same file id where the drive keeps file ids, files with the same size and modified time) and no new name is taken by another item now. Otherwise it renames nothing (error.code changed).",
        "A rename never replaces an existing file or folder.",
        "Every apply goes into VibeRename's own undo journal (the newest 20 batches are kept): undo <id> takes it back, from here or from the window's History, and the window's renames can be undone here by their id.",
        "A rename or undo cut short (this exe killed on a timeout, VibeRename closed, the PC off) waits as an interrupted batch: history lists it, apply refuses only plans over its items (error.state interrupted, error.items names it), and recover <id> --old-names or --new-names settles it (VibeRename's window offers the same when it starts).",
        "Lists that grow with the input are capped by --limit, with a _total key beside each and more when anything was cut; counts are always whole. summary, where there is one, comes first and holds counts only.",
        "Plans are kept in VibeRename's own local data folder (plans) and removed 30 days after they were made. That folder and the journal are used only as themselves: a link at either, or in either, is refused (error.state link), never followed.",
        "Names and paths are given exactly as they are. A name that is not valid Unicode is given lossily with \"lossy\": true, and is never renamed.",
        "Times are local, with their offset (RFC 3339). Sizes are in bytes.",
        "This exe never opens a window, never asks for administrator rights and never goes online. Of the window's settings (prefs.json) it changes only the presets, with presets save and presets delete, under the lock the window's own settings store takes.",
        "A share is opened only on a server the person uses: one with a drive letter mapped to it, the window's last folder, or one this command line names itself (plan's paths, --share). A plan or batch file never makes a server known. Links on a share are the server's to follow, as in the window.",
        "VibeRename's own folders are named without Windows checking them, and one kept on a server (a roaming or redirected profile) is never opened: a command that needs it is refused (error.state profile_off_pc): with the settings folder there, presets and plan --preset, while the window's last folder is not remembered and plan, apply, undo and recover say so in their result (settings: \"not_read\"); with the local data folder there, everything but help, version and presets. An output inside such a folder is refused (own_folder) by its text alone.",
    ],
    on_panic: Some(panic_marks_run),
    on_refused: Some(copy_refused),
    run_id: Some(runs::is_id),
};

const PLAN: core::Cmd = core::Cmd {
    name: "plan",
    purpose: "Works out new names with VibeRename's steps and saves them as a plan. Changes nothing on disk.",
    args: &[core::Arg { name: "paths", ty: core::Type::Path, required: true, many: true, meaning: "One folder: what is in it (with --subfolders, in its subfolders too). One file, or several paths: exactly those items. Not VibeRename's own folders. A share typed here (\\\\server\\share\\...) is opened as the window's folder field opens it: its server is taken as one you use for this plan (apply, undo and recover of it need that share named again with --share, unless a drive letter is mapped to the server or VibeRename remembers it)." }],
    options: &[
        core::Opt::value("--steps", core::Type::Json, core::Def::None, "The steps, a JSON array (help steps lists every kind with examples), or @file to read the array from a file (a regular file of at most 1 MiB)."),
        core::Opt::value("--preset", core::Type::Text("preset name"), core::Def::None, "The steps of a preset saved in the window (case-blind name; the presets command lists them), instead of --steps."),
        core::Opt::flag("--subfolders", "With one folder: its subfolders' contents too."),
        core::Opt::value("--what", core::Type::Words(&["files", "folders", "both"]), core::Def::None, "What is renamed. Default: files for a folder; for paths given, what they are (files, folders, or both)."),
        core::Opt::value("--filter", core::Type::Text("wildcards"), core::Def::None, "Only names matching these wildcards, like *.jpg;*.png (; or , between patterns, case-blind; a pattern without * or ? matches names that contain it). Left out: every name."),
        core::Opt::value("--sort", core::Type::Words(&["name", "modified", "taken", "size", "extension"]), core::Def::Text("name"), "The order the items are listed and numbered in: folder by folder, folders before files, then by this (taken: the date a photo was taken, else its modified date)."),
        core::Opt::flag("--descending", "Reverse the sort order."),
        core::Opt::flag("--hidden", "Include hidden and system items (and go into hidden subfolders)."),
        core::Opt { name: "--exclude", kind: core::Kind::Repeat(EXCLUDE_MAX), ty: core::Type::Path, default: core::Def::None, meaning: "Leave this item out, as unticking its row in the window does: it keeps its name, and clashes are judged with it keeping it. Matched by the file system's identity (file id), not by spelling; a path that is not one of the listed items is a usage error, and one file listed as several items (hard links) is refused (error.state ambiguous). Give it once per item, at most 1000 times." },
        core::Opt::value("--show", core::Type::Words(&["all", "renames", "problems"]), core::Def::Text("all"), "Which rows items lists: every row, the renames, or the conflicts and invalid names. counts stay whole."),
        core::limit(0, LIMIT_MAX, ITEMS_LIMIT as u64, "At most this many rows in items (and in unreadable); items_total says how many there are, more says whether any were cut. 0 lists none."),
    ],
    examples: &[
        r#"plan C:\Photos\Trip --steps "[{\"kind\":\"replace\",\"find\":\"IMG_\",\"with\":\"Trip \"}]""#,
        r#"plan C:\Photos\Trip --subfolders --filter *.jpg --sort taken --steps @steps.json --show renames --limit 20"#,
        r#"plan C:\Photos\Trip --steps @steps.json --exclude C:\Photos\Trip\IMG_0001.jpg --exclude C:\Photos\Trip\IMG_0002.jpg"#,
        r#"plan C:\Docs\a.txt C:\Docs\b.txt --preset "Clean names" --out plan.json"#,
    ],
    result: "summary, then plan { id, file, folder, counts { rename, unchanged, left_out, conflict, invalid }, ready, show, items [ { from, to, status, flag, note } ], items_total, unreadable [ paths ], unreadable_total, more }. from and to are full paths (to: where the item will be once the plan is applied); note says why. ready is true when something gets renamed and nothing is in conflict or invalid: when the window's Rename button would be on. Only a ready plan can be applied. file is the saved plan, for a person to look at. unreadable: paths given or subfolders that could not be read. A photo's date taken is read from the file itself, never through a link (flag link: its modified date stood in). Folders: on this PC's own disks each folder is walked step by step and never through a link (a junction onto a local drive or a volume mounted in a folder is followed to its target and walked there); a folder on a server the person already uses (a share, or a drive letter mapped to it) passes by the path rule and a probe that it is a folder on that same server, and links on the share are followed by the server, as always. A folder that cannot pass refuses the plan (error.state, error.path). With VibeRename's settings folder not on this PC the result also holds settings: \"not_read\" (beside a refusal too, with its own summary): the window's last folder was not taken as a server you use.",
    values: &[("status", &["rename", "unchanged", "conflict", "invalid"]), ("flag", &["no_exif", "online_only", "link", "left_out"])],
    one_of: &[&["--steps", "--preset"]],
    ..core::Cmd::EMPTY
};

const APPLY: core::Cmd = core::Cmd {
    name: "apply",
    purpose: "Carries out a saved plan through VibeRename's journal (crash-safe, undoable), exactly as planned, once. It runs until it is done, however big the plan: for a big one (thousands of items, or on a network share) use start apply, since a caller that ends apply on a timeout leaves an interrupted batch (history, recover).",
    args: &[core::Arg { name: "plan id", ty: core::Type::Text("plan id"), required: true, many: false, meaning: "The id plan printed (digits and a dash). Plans are read from VibeRename's own plans folder only (a path is refused), and only while they are at most 30 days old." }],
    options: &[core::limit(0, LIMIT_MAX, ITEMS_LIMIT as u64, "At most this many rows in items (failed rows first); items_total and more say what was cut. Under start, at most 200."), SHARE],
    examples: &["apply 001795410101797-63196", r"apply 001795410101797-63196 --share \\nas\photos"],
    result: "summary, then applied { plan, undo, counts { renamed, failed }, items [ { from, to, result, reason, note } ], items_total, more }: as the run itself reports it, failed rows listed first (reason a code, note the engine's words); undo is the batch id for undo. A plan counts as applied from the moment its run starts: one whose batch is rolled back later (by recover or by the window) is not applied again, and one whose apply was killed before its first rename is used up too, with nothing renamed (make a new plan). error.code partial (exit 1, result kept): some items renamed and some not, or all renamed but the journal not finished (error.state interrupted, error.items [ { batch, folder, time } ]: recover settles it). Refused with error.code changed and error.items [ { path, why } ], nothing renamed, when any item is no longer what the plan saw, a new name is taken now, or a planned folder is gone or is not the folder the plan was made in. The plan file is not taken as written: apply works the plan out again from its saved source, view, steps and left-out rows, as plan did, and every row it renames (folder, old and new name, status, file id, size and time) and every folder must equal the result (else changed, nothing renamed, the plan still unused), as the window's check before its Rename looks only at the rows it renames: a row that only keeps its name, gone or changed, and a file that came since (not in the plan: never renamed) do not stop it; ready is computed then, never read; a plan file whose steps do not read or whose rows or folders lack the file ids this drive keeps is refused (error.state damaged). While it renames, the planned folders are held (none of them, nor a folder above one, can be renamed or swapped meanwhile), and each item is opened inside its held folder as itself and renamed by that handle only when it is still the very file the plan saw (its file id; its size and time where the drive keeps no ids): anything else at its name, a link among them, is left alone (result failed, reason changed), and an item whose folder below a renamed folder is not reached as itself is left alone (reason folder_changed). Every planned folder is reached again right before renaming, as plan reaches it (local folders walked step by step and never through a link but a junction onto a local drive or mounted volume; folders on a server the person uses by the path rule and a probe, links on the share followed by the server): one that cannot pass is refused (error.state link, link_elsewhere, odd_name, placeholder, too_deep, device, unknown_folder, unknown_server; error.path), nothing renamed. Refused (error.state): not_ready; done (applied already, its batch in detail); interrupted (this plan's apply, or another batch over the same items, was cut short: error.items [ { batch, folder, time } ], see recover; an interrupted batch elsewhere does not block); own_folder. busy (error.state running) while another apply of the same plan, or another VibeRename over the same items, runs, or when another apply over the same folders started at the same moment and its batch is the earlier one (error.items names it; nothing renamed, and the plan stays applicable). An apply in which no item could be renamed leaves no batch, and its plan stays applicable. With VibeRename's settings folder not on this PC the result also holds settings: \"not_read\" (beside a refusal too, with its own summary): the window's last folder was not taken as a server you use.",
    values: &[("result", &["renamed", "failed"]), ("reason", &["in_use", "denied", "taken", "gone", "changed", "folder_changed", "write_protected", "name_refused", "too_long", "journal", "put_back", "stranded", "failed"])],
    startable: true,
    ends: true,
    ..core::Cmd::EMPTY
};

const UNDO: core::Cmd = core::Cmd {
    name: "undo",
    purpose: "Renames one batch back, exactly as the window's Undo does. Items renamed, moved or deleted since are left as they are.",
    args: &[core::Arg { name: "batch id", ty: core::Type::Text("batch id"), required: true, many: false, meaning: "The batch to undo, always given: apply prints it, history lists them. undo never picks a batch by itself (the newest may be a rename made in the window)." }],
    options: &[core::limit(0, LIMIT_MAX, ITEMS_LIMIT as u64, "At most this many entries in each of items, left_alone and failed; the _total keys and more say what was cut."), SHARE],
    examples: &["undo 001795410101846-17420-000"],
    result: "summary, then undo { id, undone, items [ { from, to } ], items_total, left_alone [ { path, reason, detail } ], left_alone_total, failed [ { path, reason, detail } ], failed_total, still_to_undo, more }. reason is a code, detail the engine's words. still_to_undo counts items that could not be looked at (a drive away): a later undo takes them. error.code partial when some items were undone and some not, or the journal could not be finished after items moved (error.state interrupted, error.items names the batch for recover). changed or io when none was. Refused with error.state: interrupted (this batch was cut short: see recover), interrupted_newer, newer_batch (undo the newer one first), undone, nothing_left, given_up, away, other_volume, folder_changed, blocked; busy (running) while another VibeRename runs it. Every folder of the batch is reached first, as plan reaches folders (local ones walked step by step and never through a link but a junction onto a local drive or mounted volume; ones on a server the person uses by the path rule and a probe, links on the share followed by the server; a server the batch file names is never taken as one the person uses, and every folder's text is judged before any is reached): one that cannot pass is refused (error.state link, link_elsewhere, odd_name, placeholder, too_deep, device, unknown_folder, unknown_server; error.path), nothing undone. A batch file that is not one VibeRename wrote (it does not read, or it lacks the file ids VibeRename records on a drive that keeps them) is refused (error.state damaged). The batch's folders are held while it runs, and each item is opened inside its held folder as itself and renamed back by that handle only when it is the very file the batch renamed (its file id where the drive keeps ids; on a drive that keeps none, such as a FAT32 or exFAT stick, a file's size and last write and a folder's creation time as the batch recorded them, or its name and kind alone for a batch recorded before VibeRename kept those): anything else at its name is left alone (reason replaced or changed). busy only when another VibeRename holds the batch's claim. With VibeRename's settings folder not on this PC the result also holds settings: \"not_read\" (beside a refusal too, with its own summary): the window's last folder was not taken as a server you use.",
    values: &[("reason", &["renamed_since", "replaced", "changed", "away", "other_volume", "folder_changed", "folder_left", "ambiguous", "not_found", "unknown", "failed"])],
    ..core::Cmd::EMPTY
};

const RECOVER: core::Cmd = core::Cmd {
    name: "recover",
    purpose: "Settles one interrupted batch (VibeRename or this exe was killed, or the PC went off, in the middle of a rename or an undo) without the window. Choose the old or new names.",
    args: &[core::Arg { name: "batch id", ty: core::Type::Text("batch id"), required: true, many: false, meaning: "The interrupted batch: history lists it with state interrupted, and a refusal of apply names it in error.items." }],
    options: &[
        core::Opt::flag("--old-names", "Every item ends with its name from before the rename. For an interrupted rename that rolls it back; for an interrupted undo it finishes the undo."),
        core::Opt::flag("--new-names", "Finish an interrupted rename or roll back an interrupted undo. An item that failed before a rename was interrupted goes back to its old name and is listed in left."),
        core::Opt::flag("--give-up", "The window's Give up: finish the batch and give up on the items it cannot reach (a drive gone for good). Those keep whatever names they have, are no longer this batch's to undo, and the batch is closed, so it no longer blocks plans over them. It gives up on the items the batch says are waiting (history <id>), no more: when more are out of reach now, nothing is done (error.state waiting_grew) and the batch says the new number, for a second recover --give-up."),
        core::limit(0, LIMIT_MAX, ITEMS_LIMIT as u64, "At most this many entries in each of items and left; the _total keys and more say what was cut."),
        SHARE,
    ],
    examples: &["recover 001795410101846-17420-000 --old-names", "recover 001795410101846-17420-000 --give-up"],
    result: "summary, then recovered { batch, kind (rename or undo: what was cut short), ended (the requested old_names or new_names, with exceptions in left), state, counts { moved, settled, left, still_out_of_reach, given_up }, items [ { from, to } ], items_total, left [ { path, reason, detail } ], left_total, more, undo (the batch id when it can be undone) }. With --give-up, ended is the finish (new_names for a rename, old_names for an undo) and given_up counts the items given up on (listed in left, reason away; partial only when more are left); error.code changed (error.state waiting_grew, result { summary, waiting }) when more are out of reach than the batch said, nothing done. state closed: rolled back completely and gone from the journal; interrupted: items out of reach keep it open. Every item is found by its file id first; items out of reach (a drive away) or that cannot be told apart are left as they are, and then error.code is partial (exit 1, result kept) and the batch stays interrupted: run recover again once they are back. recover changes no plan: the plan whose apply made the batch counts as applied already (see apply). busy (error.state running) while another VibeRename runs or recovers it; refused (error.state done, undone, ...) when it was not interrupted, or (claim_blocked, error.path) when a folder or read-only file VibeRename did not make is where the batch's claim file goes and could not be cleared. Every folder of the batch is reached first, as undo reaches them; one that cannot pass is refused (error.state link, link_elsewhere, odd_name, placeholder, too_deep, device, unknown_folder, unknown_server; error.path), nothing changed; a batch file VibeRename did not write is refused (error.state damaged), and each item is moved by handle inside its held folder only when it is the very file the batch renamed (reason changed otherwise), as undo moves them. A link where the batch's claim file goes is refused (error.state link, error.path). With VibeRename's settings folder not on this PC the result also holds settings: \"not_read\" (beside a refusal too, with its own summary): the window's last folder was not taken as a server you use.",
    values: &[("state", &["closed", "done", "partly_undone", "undone", "interrupted"]), ("kind", &["rename", "undo"])],
    one_of: &[&["--old-names", "--new-names", "--give-up"]],
    ..core::Cmd::EMPTY
};

/// The most `--share`s one line takes.
const SHARE_MAX: usize = 8;

/// `--share` (apply, undo, recover): a share the caller names, whose server is then one the person
/// uses for this command only, as a share typed into plan's paths is for plan. A plan or batch
/// file never names one (it is the caller's text, never the file's).
const SHARE: core::Opt = core::Opt {
    name: "--share",
    kind: core::Kind::Repeat(SHARE_MAX),
    ty: core::Type::Text("share"),
    default: core::Def::None,
    meaning: "A share the plan's or batch's folders are on, as \\\\server\\share: that server is taken as one you use for this command, as a share typed into plan's paths is for plan (a plan or batch file never makes a server known). Needed only for a server with no drive letter mapped to it that VibeRename does not remember. Every folder is still judged by the path rule. At most 8.",
};

const HISTORY: core::Cmd = core::Cmd {
    name: "history",
    purpose: "Lists the batches that can still be undone and every interrupted one (for recover), newest first (the journal the window's History shows); with --all every batch kept; with an id, that batch and its items.",
    args: &[core::Arg { name: "id", ty: core::Type::Text("batch id"), required: false, many: false, meaning: "One batch: its items, where each is by the journal." }],
    options: &[
        core::Opt::flag("--all", "Every batch kept: also undone ones and those with nothing left to undo."),
        core::Opt::value("--limit", core::Type::Number { min: 0, max: LIMIT_MAX }, core::Def::None, "At most this many batches (default 20), or with an id this many items (default 200); the _total key and more say what was cut."),
    ],
    examples: &["history", "history --all", "history 001795410101846-17420-000"],
    result: "summary, then batches [ { id, time, folder, state, files, folders, partly_undone, given_up, can_undo_now, blocked, blocked_detail } ], batches_total, damaged, more: blocked is a code (as undo's error.state) or null, blocked_detail the engine's words. damaged counts the batch files in the journal that could not be read: they are not in batches (0: none). An interrupted (or running) batch is { id, time, folder, state, kind, items, waiting { reason, at, items } or null, going }. With an id: summary, then batch { id, time, folder, state, kind, going, counts { items, new_names }, items [ { from, to, now, name (old, new or temporary), given_up } ], items_total, more }. time is null when it cannot be told. going says whether a VibeRename is running an interrupted batch right now, as its claim file shows in the journal folder's listing (true, false, or null when that cannot be told: a leftover from before this PC started, say); it is for showing only: undo and recover leave the deciding to the batch's claim itself, and answer busy only when another VibeRename really holds it. While a batch runs, its log can be read, so new_names counts what is renamed so far.",
    values: &[("state", &["done", "partly_undone", "undone", "interrupted", "running"])],
    not_together: &[&["id", "--all"]],
    default_notes: &[("--limit", "20 batches; with an id, 200 items")],
    ..core::Cmd::EMPTY
};

const PRESETS: core::Cmd = core::Cmd {
    name: "presets",
    purpose: "Lists the presets saved in the window, with their steps; presets save and presets delete change them as the window's Save preset and Delete preset do.",
    args: &[
        core::Arg { name: "action", ty: core::Type::Words(&["save", "delete"]), required: false, many: false, meaning: "Left out: list them. save: keep --steps under the name (a preset of that name, case-blind, is replaced in its place; else it is added last). delete: remove the preset of that name." },
        core::Arg { name: "name", ty: core::Type::Text("preset name"), required: false, many: false, meaning: "The preset's name, with save and delete (blanks at either end dropped, as the window drops them; at most 200 characters)." },
    ],
    options: &[core::Opt::value("--steps", core::Type::Json, core::Def::None, "With save: the steps, a JSON array (help steps lists every kind), or @file to read the array from a file (a regular file of at most 1 MiB).")],
    examples: &["presets", r#"presets save "Clean names" --steps "[{\"kind\":\"cleanup\"}]""#, r#"presets delete "Clean names""#],
    result: "summary, then presets [ { name, steps } ]: steps in the form --steps takes. save: summary, preset { name, steps }, replaced (the steps it had before, or null when it is new). delete: summary, deleted { name, steps } (presets save with those steps puts it back, last). save and delete write the window's settings file (prefs.json) under the lock the window's own settings store takes, change nothing else in it, and never write a file that does not read as its settings (error.state damaged); busy (error.state settings_busy) when the lock stayed taken for 5 s. A VibeRename window open now keeps its own list until it starts again.",
    ..core::Cmd::EMPTY
};

const START: core::Cmd = core::Cmd {
    purpose: "Starts apply in the background and answers at once with the run's id: for a plan too big to finish within a caller's timeout. One background apply at a time (a second is busy, error.state cap, error.items the live run's id); status, stop and runs follow the run.",
    result: "summary, then run { id, file, pid, pid_started, plan }. The run file (in VibeRename's runs folder, or at start's --out; status reads it) says state waiting, running (progress { done, total }, batch: the batch id once renaming begins), then done (applied: the report apply prints), stopped, failed or interrupted. While it runs it holds counts only; names are in the final report alone. While a run is going its file is replaced whole now and then: a reader that finds it missing for an instant should try once more. The plan is checked as apply checks it before anything is started, and again by the background copy. A link at VibeRename's own runs folder refuses background runs (error.state link).",
    ..core::START
};

const STATUS: core::Cmd = core::Cmd {
    purpose: "The state of a background apply, rebuilt from its run file.",
    result: "summary, state, stale (true: a going run whose process is gone), quiet_ms (how long the run file has been quiet), settled (true: this status found the run's process gone and marked its run file interrupted, or failed when nothing was renamed yet; see history and recover), run { id, file, pid, pid_started, plan, limit }, progress { done, total }, batch, batch_state, applied (the final report: plan, undo, counts, items [ { from, to, result, reason } ], items_total, more; null before the end), error { code, message, state, items [ { batch } ] } when the apply did not do everything. Everything is rebuilt from the file's checked fields; the file's own text is never shown.",
    values: &[("state", &["waiting", "running", "done", "stopped", "failed", "interrupted"]), ("batch_state", &["interrupted", "done", "partly_undone", "undone", "closed", "running", "damaged"])],
    ..core::STATUS
};

const STOP: core::Cmd = core::Cmd {
    purpose: "Asks a background apply to stop between two items.",
    result: "id, state (the state the run ended in; for a run that had ended already, that state), batch, ended_outside. A run stopped while renaming leaves its batch interrupted: error.code partial, error.state interrupted, error.items [ { batch } ]; recover <batch> settles it. One stopped before it renamed anything renamed nothing (its plan stays applicable). A run that does not answer within 10 seconds is ended from outside (only this program's own process, checked by its id and start; ended_outside true) and answers as above; refused (error.state needs_admin) when its process may only be ended by an elevated companion; busy (error.state not_finished) when even that could not be done.",
    ..core::STOP
};

const RUNS: core::Cmd = core::Cmd {
    purpose: "Lists the background applies' run files, newest first.",
    result: "runs [ { id, file, state, stale, quiet_ms, plan, batch, progress { done, total }, summary } ], runs_total, cut (true when the runs folder held more entries than one listing reads: runs_total is then only the runs among those read, at least that many), skipped (run files that could not be read), more. A run whose process is gone is marked interrupted (or failed) as it is listed. Run files go 30 days after they were made.",
    ..core::RUNS
};

/// The background copy of `start apply`: `_detached <id> <file> apply <plan id> [--limit N]`.
const DETACHED: core::Cmd = core::Cmd {
    name: CHILD,
    hidden: true,
    starts: true,
    args: &[
        core::Arg { name: "id", ty: core::Type::RunId, required: true, many: false, meaning: "" },
        core::Arg { name: "file", ty: core::Type::Path, required: true, many: false, meaning: "" },
        core::Arg { name: "command", ty: core::Type::Text("command name"), required: true, many: false, meaning: "" },
    ],
    ..core::Cmd::EMPTY
};

/// `help steps`, core's topic: the step kinds (`help_steps`).
fn steps_topic() -> J {
    help_steps()
}

/// The panic hook's last step (`App.on_panic`): a background apply's run file says failed, never
/// running for ever (`cli_runs::panic_mark` is bounded at about 1.5 s: at most a second waiting
/// for a save under way, then its two writes; it lets no save follow).
fn panic_marks_run(_at: Option<&str>) {
    if runs::live().is_some()
        && let Some(doc) = PANIC_DOC.lock().ok().and_then(|g| g.clone())
    {
        runs::panic_mark(&doc);
    }
}

/// The app's local data folder, set once by `run` before core takes over (core's pattern for the
/// hooks, which get no services and may run on another thread): `copy_refused` finds the runs
/// folder there.
static LOCAL_DATA: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Core refused the background copy's line before its body ran (`App.on_refused`): the `start`
/// waiting for it hears so (`copy_refused_in`).
fn copy_refused(args: &[OsString], f: &core::Failure, _doc: &str) {
    if let Some(local_data) = LOCAL_DATA.get() {
        copy_refused_in(local_data, args, f);
    }
}

/// `cli_runs::refuse_start` for the copy named in `args` (`_detached <id> ...`), with core's code
/// and state.
fn copy_refused_in(local_data: &Path, args: &[OsString], f: &core::Failure) {
    let Some(c) = args.get(1..).and_then(runs::child) else { return };
    let mut r = runs::Refusal::new(f.code, "The background apply did not begin.");
    if let Some(s) = f.state {
        r = r.state(s);
    }
    runs::refuse_start(&runs_config_at(local_data), &c.id, &r);
}

/// The line, judged beyond the table: `start apply`'s `--limit` goes up to 200 (the run file holds
/// the final report), while `apply`'s own goes to the scanner's limit. Nothing is opened here.
fn prepare(p: &core::Parsed) -> Result<(), core::Usage> {
    if p.name() == "apply" && p.started_by().is_some() && limit(p, ITEMS_LIMIT) > RUN_LIMIT_MAX {
        let given = p.number("--limit").unwrap_or_default().to_string();
        return Err(core::usage(&APP, p.started_by(), "start apply's --limit goes up to 200.", Some(OsStr::new(&given))));
    }
    Ok(())
}

/// The command's body: what the line asks (core's parse, `call.parsed()`), through the commands
/// here; their `Doc` becomes core's `Outcome` (a usage error among them is exit 2, no result, no
/// `--out`).
fn body(call: &core::Call, env: &mut Env) -> core::Outcome<J> {
    let p = call.parsed();
    if let Err(d) = shares_ok(p, env.places) {
        return core::Outcome { result: d.result, error: d.error.map(|e| *e) };
    }
    let done = match (p.name(), p.started_by()) {
        ("apply", Some("start")) => start_cmd(p, call, env),
        ("apply", Some(CHILD)) => Ok(detached(p, call, env)),
        ("plan", _) => plan_cmd(p, call, env),
        ("apply", _) => apply_cmd(p, env),
        ("undo", _) => undo_cmd(p, env),
        ("recover", _) => recover_cmd(p, env),
        ("history", _) => history_cmd(p, env),
        ("presets", _) => presets_cmd(p, call, env),
        ("status", _) => status_cmd(p, call, env),
        ("stop", _) => stop_cmd(p, call, env),
        ("runs", _) => runs_cmd(p, call, env),
        _ => Ok(Doc::ok(J::Obj(Vec::new()))),
    };
    let d = done.unwrap_or_else(|d| d);
    core::Outcome { result: d.result, error: d.error.map(|e| *e) }
}

/// One command line to its document and exit code, printing nothing (core's `execute`): what the
/// tests drive with a scratch folder and fakes. The world is the guard's own (paths, probe,
/// writer), the app's own folders protected, the token's elevation as read (null when it cannot
/// be).
pub fn execute(args: &[OsString], env: &mut Env) -> (String, i32) {
    // Live checks of the panic hook only: a panic on request (dev-hooks builds).
    #[cfg(feature = "dev-hooks")]
    if std::env::var_os("VIBERENAME_DEV_PANIC").is_some() {
        panic!("a panic on request (VIBERENAME_DEV_PANIC)");
    }
    let probe = env.probe;
    let elevated = guard::elevation();
    // The own folders off this PC (a profile kept on a server) are never opened: left out of the
    // protected list (which opens what it holds; the system folders too unless the token clearly
    // is not elevated), an output inside one refused by its text (core's `off_pc_refusal`), and a
    // command that needs one refused (`profile_off_pc`, `needs_off_pc`).
    let (protected, off_pc) = guard::protected_on_pc(&own_all(env), elevated != Some(false));
    let config_off = off_pc.contains(&env.config);
    let local_off = off_pc.contains(&env.local_data);
    // The servers a share path may name on this line: the person's (a mapped drive letter; the
    // window's last folder, unless the settings folder is off this PC) and those the caller typed
    // (plan's paths, --share): never one read from a plan, batch or other file.
    let places = CallPlaces { inner: env.places, remembered: !config_off, typed: core::parse(&APP, args).map(|p| typed_servers(&p)).unwrap_or_default() };
    let world = core::World { places: &places, probe, write: &guard::write_output, protected, elevated, cwd: cwd() };
    if let Some(refused) = core::off_pc_refusal(&APP, args, &world, &off_pc) {
        return refused;
    }
    let mut call_env = Env { config: env.config.clone(), local_data: env.local_data.clone(), portable: env.portable.clone(), also: env.also.clone(), hook: &mut *env.hook, places: &places, probe, spawn: env.spawn, alive: env.alive, halt: env.halt };
    core::execute(&APP, args, &world, prepare, |(), call| {
        if needs_off_pc(call.parsed(), config_off, local_off) {
            return core::Outcome::fail(profile_off_pc());
        }
        // A portable copy whose data folder, its config or local, or local\journal, is a link: every command
        // that reads or writes them is refused, naming the link, as the window then reads and
        // writes nothing there (an --out the rules refuse was refused before this, as always).
        if uses_own_folders(call.parsed())
            && let Some(dir) = call_env.portable.as_deref().filter(|d| crate::portable::data_root_is_link(d))
        {
            let d = data_link_refusal(dir);
            return core::Outcome { result: d.result, error: d.error.map(|e| *e) };
        }
        let mut out = body(call, &mut call_env);
        // A command that did its job without the window's settings says so; one
        // that was refused says so too (the refusal it explains best: a folder on a server known
        // only from the window's last folder, `unknown_server`), in a result beside the error. A
        // wrong line (usage) keeps no result.
        if config_off && settings_unread(call.parsed()) {
            match out.result.as_mut() {
                Some(r) => r.set("settings", "not_read"),
                None if out.error.as_ref().is_some_and(|e| e.code != "usage") => out.result = Some(J::result(SETTINGS_NOT_READ, vec![("settings", J::from("not_read"))])),
                None => {}
            }
        }
        out
    })
}

/// The summary of the result beside a refusal when the settings were not read (`settings_unread`).
const SETTINGS_NOT_READ: &str = "VibeRename's settings folder is not on this PC, so the window's settings were not read and its last folder's server was not taken as one you use.";

/// Whether the command, run with the settings folder off this PC, did without something it reads
/// from the window's settings when they are on this PC: plan, apply, undo and recover take the
/// window's last folder's server as one the person uses (prefs.json `folder`). Their own answers,
/// a refusal's too, then say `settings: "not_read"`; a background apply's run file and `start`'s
/// answer keep their shape (status rebuilds them field by field).
fn settings_unread(p: &core::Parsed) -> bool {
    p.started_by().is_none() && matches!(p.name(), "plan" | "apply" | "undo" | "recover")
}

/// Whether the command needs one of VibeRename's own folders that is off this PC: the settings
/// folder (presets, plan --preset), or the local data folder (plans, the journal, runs: every
/// command but presets). help and version need neither.
fn needs_off_pc(p: &core::Parsed, config_off: bool, local_off: bool) -> bool {
    let settings = p.name() == "presets" || (p.name() == "plan" && p.given("--preset"));
    (config_off && settings) || (local_off && p.name() != "presets")
}

/// The servers a share path may name on one command line: the person's own (`inner`: a drive
/// letter mapped to it; the window's last folder when `remembered`, i.e. the settings folder is on
/// this PC), and the servers of shares the caller typed on this line (`typed_servers`).
struct CallPlaces<'a> {
    inner: &'a dyn Places,
    remembered: bool,
    typed: Vec<String>,
}

impl Places for CallPlaces<'_> {
    fn remembered(&self) -> Vec<String> {
        let mut v = if self.remembered { self.inner.remembered() } else { Vec::new() };
        v.extend(self.typed.iter().cloned());
        v
    }
    fn connected(&self) -> Vec<String> {
        self.inner.connected()
    }
}

/// The servers of the shares the caller typed on this line, as the window's folder field takes a
/// typed share: plan's paths, and apply's, undo's and recover's `--share` (also under start and in
/// the background copy, whose line is apply's own). Only a plain `\\server\share` spelling names a
/// server here (`cli_guard::classify`); the path rule still judges every path and folder, so a
/// server form it refuses (`@SSL`, a port, a device spelling) stays refused. Never `--exclude`
/// (its items are in plan's folders), `--steps @file` or `--out`, and never text from a file.
fn typed_servers(p: &core::Parsed) -> Vec<String> {
    let mut texts: Vec<&OsStr> = Vec::new();
    if p.name() == "plan" && p.via.is_none() {
        texts.extend(p.args.iter().map(OsString::as_os_str));
    }
    if options_of(p).iter().any(|o| o.name == SHARE.name) {
        texts.extend(p.texts(SHARE.name));
    }
    texts
        .into_iter()
        .filter_map(|t| match guard::classify(Path::new(t)) {
            Ok(guard::Form::Share(server)) => Some(server),
            _ => None,
        })
        .collect()
}

/// The options a parsed line's command declares.
fn options_of(p: &core::Parsed) -> &'static [core::Opt] {
    APP.commands.iter().find(|c| c.name == p.name() && !c.hidden).map_or(&[], |c| c.options)
}

/// apply's, undo's and recover's `--share`s: each a plain share (`\\server\share`, the path rule's
/// text test passed with the line's servers), else a usage error with the value.
fn shares_ok(p: &core::Parsed, places: &dyn Places) -> Result<(), Doc> {
    if !options_of(p).iter().any(|o| o.name == SHARE.name) {
        return Ok(());
    }
    for v in p.texts(SHARE.name) {
        let plain = matches!(guard::classify(Path::new(v)), Ok(guard::Form::Share(_)));
        if !plain || guard::check_path(Path::new(v), &cwd(), places).is_err() {
            return Err(Doc::from(core::usage(&APP, None, "--share takes a share as \\\\server\\share.", Some(v))));
        }
    }
    Ok(())
}

/// Run one command line for the companion's `main` (core's `run`: the panic hook first, then the
/// one document printed to stdout); the exit code: 0 done, 1 not done, 2 the line was wrong.
pub fn run(args: &[OsString], env: &mut Env) -> i32 {
    // The hooks write into the runs folder: only one on this PC is handed to them.
    if guard::on_this_pc(&env.local_data) {
        let _ = LOCAL_DATA.set(env.local_data.clone());
    }
    core::run(&APP, || (), |_| execute(args, env))
}

// ---------- a profile kept off this PC (the known folders fetched unverified) ----------
//
// The exe names the app's folders without Windows checking that they are there
// (`host::paths_unverified`): that check opens the folder, so AppData redirected to a share (HKCU
// `User Shell Folders`, no administrator needed) would be contacted with the person's sign-in
// before any rule here saw its text. The text is judged instead, by the family's shared block
// (`cli_guard::on_this_pc`, `protected_on_pc`, `split_on_pc`, `inside_by_share`; core's
// `PROFILE_OFF_PC` and `off_pc_refusal`), which this file carried a copy of until 2026-11-30.

/// The refusal of a command that needs VibeRename's own folders when they are not on this PC.
fn profile_off_pc() -> core::Failure {
    core::Failure::refused("VibeRename's own folders are on another computer (this user's profile is kept on a server), so they were not opened and nothing was done.", PROFILE_OFF_PC)
}

/// `--limit` as given or as the table defaults it; `default` where the table gives none
/// (`history`, whose default depends on the line).
fn limit(p: &core::Parsed, default: usize) -> usize {
    p.number("--limit").map_or(default, |n| usize::try_from(n).unwrap_or(usize::MAX))
}

// ---------- paths: every path goes through the family's guard (the vibeware-cli library's `cli_guard`) ----------
//
// A path the caller names (plan's paths, --exclude, --steps @file) is made a `cli_guard::Checked`
// by `check_path` (the text alone, before anything opens it) before anything opens or
// resolves it; so are the paths of the app's own plans and of the scan's rows before the
// own-folder rules open them. Every helper here that opens a path takes a `Checked`. `--out` is
// core's (checked through the guard before any work, written by the guard's writer). The engine
// (scan, preview, apply) gets the plain absolute form of a checked path (`engine`).

/// The app's own folders (`config`, `local_data`) that are on this PC: the ones the file system
/// is asked about (`cli_guard::inside`, `contains` and `Protected` open them).
fn own(env: &Env) -> Vec<PathBuf> {
    guard::split_on_pc(&own_all(env)).0
}

/// The folders in use and the other place's (`also`): all of them the app's own.
fn own_all(env: &Env) -> Vec<PathBuf> {
    [env.config.clone(), env.local_data.clone()].into_iter().chain(env.also.iter().cloned()).collect()
}

/// A portable copy's `VibeRename-data` beside the exe, made right before the first write: the
/// shared library makes the data folder and the parts below it, not the one above it. One that is
/// a link (a junction or a symbolic link) is refused: the library would go through a junction
/// there, and anyone holding the stick could send the writes elsewhere.
fn make_data_root(env: &Env) -> Result<(), Doc> {
    let Some(dir) = &env.portable else { return Ok(()) };
    let root = dir.join(crate::portable::DATA);
    if let Err(e) = crate::portable::make_data_root(dir) {
        return Err(Doc::fail("io", format!("VibeRename-data beside the exe could not be made ({}), so nothing was done.", core::os_words(&e))).also("path", path_j(&root)));
    }
    if crate::portable::data_root_is_link(dir) {
        return Err(data_link_refusal(dir));
    }
    Ok(())
}

/// A portable copy whose `VibeRename-data`, its `config` or `local`, or `local\journal`, is a link: refused,
/// naming the folder that is the link (state link).
fn data_link_refusal(dir: &Path) -> Doc {
    let link = crate::portable::data_link(dir).unwrap_or_else(|| dir.join(crate::portable::DATA));
    let named = link.strip_prefix(dir).unwrap_or(&link).display().to_string();
    Doc::fail("refused", format!("{named} beside the exe leads elsewhere through a link, which the command line never follows, so nothing was done.")).also("state", "link").also("path", path_j(&link))
}

/// Whether the command reads or writes VibeRename's own folders: every one but help and version.
fn uses_own_folders(p: &core::Parsed) -> bool {
    matches!(p.name(), "plan" | "apply" | "undo" | "recover" | "history" | "presets" | "status" | "stop" | "runs")
}

/// The app's own folders kept off this PC (a profile on a server): never opened, so judged by
/// their text alone (`cli_guard::inside_by_text`).
fn own_off_pc(env: &Env) -> Vec<PathBuf> {
    guard::split_on_pc(&own_all(env)).1
}

/// A checked path as the engine, the window and the documents keep paths (`C:\x`,
/// `\\server\share\x`, a drive as its root `C:\`): `Checked::shown()`. The guard already resolved
/// `.` and `..` and kept trailing dots and spaces; the engine opens every path in its `\\?\`
/// form again (`fsx::long`), so it names the same item, and plans, the journal and History keep
/// the window's spelling.
fn engine(c: &Checked) -> PathBuf {
    c.shown()
}

/// A path from the app's own data or from a scan of a checked folder (not typed by the caller),
/// through the path rule all the same, before the own-folder rules open it.
fn checked(env: &Env, p: &Path) -> Result<Checked, PathRefusal> {
    guard::check_path(p, &cwd(), env.places)
}

/// Is the checked path one of the app's own folders or inside one (`cli_guard::inside`: by the
/// file system, junctions, short names, `subst` and case resolved, the text as a second net)? One
/// that cannot be told counts as inside: refused, never assumed fine.
fn inside_own(env: &Env, c: &Checked) -> bool {
    !matches!(guard::inside(c, &own(env)), Ok(false)) || guard::inside_by_text(c.as_path(), &own_off_pc(env))
}

/// Does the checked folder hold one of the app's own folders, or is it one (`cli_guard::
/// contains`)? One that cannot be told counts as holding one. One kept off this PC: by text.
fn holds_own(env: &Env, c: &Checked) -> bool {
    !matches!(guard::contains(c, &own(env)), Ok(false)) || own_off_pc(env).iter().any(|o| guard::inside_by_text(o, &[c.as_path().to_path_buf()]))
}

/// What the companion does not rename, the same in `plan` and in `apply`'s look right before it
/// renames, so a ready plan is never refused at apply for it:
/// (a) an item inside the app's own folders (`inside`: whether its folder is, asked once a
///     folder); (b) a folder being renamed that is one of them or holds one (renaming `AppData`, or
///     the home folder itself, would move the data). Renaming items in a folder that merely holds
///     the data further down (the home folder's files) is ordinary work and stays allowed. An item
///     whose path the rule does not take is not renamed either.
fn untouchable(env: &Env, inside: bool, item: &Path, is_dir: bool) -> bool {
    inside
        || (is_dir
            && match checked(env, item) {
                Ok(c) => inside_own(env, &c) || holds_own(env, &c),
                Err(_) => true,
            })
}

/// Is the row a portable copy's own `portable` file, the one beside its exe that keeps it portable?
/// By the folder's text and by where it really is, as the window tells it (`preview::keep_own`).
fn own_marker(env: &Env, folder: &Path, e: &scan::Entry) -> bool {
    !e.is_dir
        && crate::portable::is_marker(e.name.as_ref())
        && env.portable.as_deref().is_some_and(|d| plan::key(d) == plan::key(folder) || fsx::final_path(d).is_some_and(|d| fsx::final_path(folder).is_some_and(|f| plan::key(&f) == plan::key(&d))))
}

/// Is the folder (plain, from a scan or a plan) one of the app's own or inside one? A path the
/// rule does not take counts as inside.
fn folder_inside_own(env: &Env, folder: &Path) -> bool {
    checked(env, folder).map_or(true, |c| inside_own(env, &c))
}

/// A path the guard refused, in core's words (`core::path_refusal`): `refused`, the guard's word,
/// the path as given; `label` is what the path is (`given`, `--exclude`, `plan's`).
fn path_refused(label: &str, given: &OsStr, r: PathRefusal) -> Doc {
    Doc::from(core::path_refusal(&APP, label, Path::new(given), r))
}

/// A path given to `plan` (an item, a folder, an `--exclude`): one VibeRename can spell, taken by
/// the path rule (text first), and not inside the app's own folders.
fn plan_path(env: &Env, label: &str, raw: &OsStr) -> Result<Checked, Doc> {
    if raw.to_str().is_none() {
        return Err(Doc::fail("refused", "A path given has a character VibeRename cannot read.".into()).also("state", "unreadable_name").also("path", raw.to_string_lossy().into_owned()).also("lossy", true));
    }
    let c = guard::check_path(Path::new(raw), &cwd(), env.places).map_err(|r| path_refused(label, raw, r))?;
    // The companion does not rename the app's own data (a): a path given inside its folders.
    // One kept off this PC: by its text, before anything opens the path.
    if guard::inside_by_text(c.as_path(), &own_off_pc(env)) {
        return Err(path_refused(label, raw, PathRefusal::OwnFolder));
    }
    match guard::inside(&c, &own(env)) {
        Ok(false) => Ok(c),
        Ok(true) => Err(path_refused(label, raw, PathRefusal::OwnFolder)),
        Err(r) => Err(path_refused(label, raw, r)),
    }
}

// ---------- the app's own folders, held; the person's folders, walked ----------
//
// The app's own files (plans, their marks and locks, the journal it shares with the window) go
// through their folder held as itself (`cli_guard::own_folder`: walked from the drive down, no link
// taken from the app's data folder on, held so it cannot be swapped): every file is made, written,
// read, listed, pruned, deleted and locked by the folder's handle, opened as itself, so a link
// planted there is refused, never followed. The person's
// folders a plan or the journal names are reached again right before the engine uses them
// (`reach`).

/// One of the app's own folders could not be held as itself (`own_folder`'s refusal), as a
/// document: `what` names it (plans, journal), `path` says where it is.
fn own_refused(what: &str, path: &Path, r: WalkRefusal) -> Doc {
    match r {
        WalkRefusal::Missing { .. } => Doc::fail("not_found", format!("VibeRename's own {what} folder is not there and could not be made, so nothing was done.")).also("path", path_j(path)),
        WalkRefusal::Os(c) => Doc::fail("io", format!("VibeRename's own {what} folder could not be opened, so nothing was done."))
            .also("state", "unknown_folder")
            .also("path", path_j(path))
            .also("detail", core::os_words(&std::io::Error::from_raw_os_error(c as i32))),
        r => Doc::fail("refused", format!("VibeRename's own {what} folder could not be held as itself (a link on the way, or not on this PC's own disks), so nothing was done.")).also("state", r.word()).also("path", path_j(path)),
    }
}

/// A held operation's refusal in words, for `detail`: Windows' own words, or the guard's word.
fn at_words(e: &AtError) -> String {
    match e {
        AtError::Io(e) => core::os_words(e),
        other => other.word().to_string(),
    }
}

/// The plans folder (`<local data>\plans`) held as itself: made when `make` (a plan is saved),
/// else None when it is not there.
fn plans_folder(env: &Env, make: bool) -> Result<Option<OwnFolder>, Doc> {
    if make {
        make_data_root(env)?;
    }
    match guard::own_folder(&env.local_data, &["plans"], make) {
        Ok(f) => Ok(Some(f)),
        Err(WalkRefusal::Missing { .. }) if !make => Ok(None),
        Err(r) => Err(own_refused("plans", &plans_dir(env), r)),
    }
}

/// The window's journal (`<local data>\journal`) through its folder held as itself
/// (`Journal::held`: every batch file, log and claim reached by that folder's handle, a window run
/// told by a listing, never by opening its files): made when `make` (apply), else, when the folder
/// is not there, a journal with nothing in it.
fn journal(env: &Env, make: bool) -> Result<Journal, Doc> {
    let dir = env.local_data.join("journal");
    if make {
        make_data_root(env)?;
    }
    match guard::own_folder(&env.local_data, &["journal"], make) {
        Ok(f) => {
            // A writer's own temporary file left by a companion killed mid-save, a day old: only
            // that name shape (`~<12 hex digits>.tmp`), never the window's files.
            if make {
                prune_own_temps(&f);
            }
            Ok(Journal::held(dir, Some(f)).with_canon(canonical_batch))
        }
        Err(WalkRefusal::Missing { .. }) if !make => Ok(Journal::held(dir, None).with_canon(canonical_batch)),
        Err(r) => Err(own_refused("journal", &dir, r)),
    }
}

/// A person's folder (named by a plan or by the journal, or listed by a scan), reached right
/// before use (`reach`).
enum Reached {
    /// On one of this PC's own disks: walked from the drive down by the guard (`walk`: each step
    /// opened as itself, relative to the one above it, no link of any kind passed, odd names
    /// refused, a cloud placeholder folder passed without being listed), its last folder held
    /// until this drops.
    Local(guard::Walked),
    /// On a share (the walk is for this PC's own disks): the path rule took it (a server the person
    /// uses) and the probe found a folder that does not lead off the server its text names.
    Share(Checked),
}

impl Reached {
    /// The path the engine is handed: the one built from the names the walk found, in the plain
    /// form the engine, the window and the journal keep (the engine opens every path in its `\\?\`
    /// form, `fsx::long`, so it opens exactly the path walked); for a share, the checked path.
    fn engine(&self) -> PathBuf {
        match self {
            Reached::Local(w) => plain_drive_path(w.as_path()),
            Reached::Share(c) => c.shown(),
        }
    }

    /// The folder's identity now (volume serial, file id): asked through the walk's held handle;
    /// for a share, of its checked path.
    fn identity(&self) -> Option<(u64, u128)> {
        match self {
            Reached::Local(w) => w.folder().and_then(|h| fsx::handle_identity(h)),
            Reached::Share(c) => fsx::identity(c.as_path()),
        }
    }
}

/// A verbatim drive path (`\\?\C:\x`) in its plain form (`C:\x`); any other path as it is.
fn plain_drive_path(p: &Path) -> PathBuf {
    let b = p.as_os_str().as_encoded_bytes();
    if b.len() >= 6 && b.starts_with(br"\\?\") && b[4].is_ascii_alphabetic() && b[5] == b':' {
        // SAFETY: the four bytes cut off are ASCII, so the rest starts on a character.
        return PathBuf::from(unsafe { OsStr::from_encoded_bytes_unchecked(&b[4..]) });
    }
    p.to_path_buf()
}

/// Why a folder was not reached (`reach`).
enum Unreached {
    /// Nothing there, or no folder there (a file in its place): not there as a folder.
    Missing,
    /// A step of it was swapped while it was walked (the walk's `changed`): `changed`, never a
    /// state word.
    Changed,
    /// Refused: the error code, the state word, and Windows' error where it gave one.
    Refused(&'static str, &'static str, Option<u32>),
}

/// The person's folder `dir` (a plain absolute path from a plan, the journal or a scan) reached
/// right before use: the path rule first (by the text: a share only on a server the person
/// uses), then on a drive the guard's walk from the drive down (no link at any step, this PC's own
/// disks only, any error but "not found" a refusal), on a share the probe (a folder, not one that
/// leads off its server). The walk runs on `check_path`'s verbatim form of the very text the engine
/// opens in its `\\?\` form, so the path judged is the path opened.
fn reach(env: &Env, places: &dyn Places, dir: &Path) -> Result<Reached, Unreached> {
    reach_with(env, places, dir, PERSON_WALK, &guard::walk)
}

/// `reach` with no junction passed (any junction on the way is `link`): for a plan or a batch so
/// old it recorded no identity at all (a contract-1 plan without item ids, a journal batch with
/// neither root nor item ids), which nothing else binds to the folders it named.
fn reach_strict(env: &Env, places: &dyn Places, dir: &Path) -> Result<Reached, Unreached> {
    reach_with(env, places, dir, STRICT_WALK, &guard::walk)
}

/// The walk of `reach_strict`: no junction passed.
const STRICT_WALK: guard::WalkRules = guard::WalkRules { junctions: false, placeholder_folders: true };

/// The walk the person's folders get: a junction onto a local drive or a local
/// mounted volume is judged by its target and walked there (Pictures moved to D: by a junction,
/// a volume mounted in a folder); any other link on the way is `link`.
const PERSON_WALK: guard::WalkRules = guard::WalkRules { junctions: true, placeholder_folders: true };

/// `reach` with the walk given (tests: a walk's answer played, such as `network` for a mapped
/// drive, which no test may touch).
fn reach_with(env: &Env, places: &dyn Places, dir: &Path, rules: guard::WalkRules, walk: &dyn Fn(&Checked, guard::WalkRules) -> Result<guard::Walked, WalkRefusal>) -> Result<Reached, Unreached> {
    let c = guard::check_path(dir, &cwd(), places).map_err(|r| Unreached::Refused("refused", r.word(), None))?;
    // The share route: a share path, and a drive path whose drive the walk says leads to another
    // machine (a mapped network drive: the path rule takes a drive letter as it is, and the
    // server is one the person uses by having mapped it), so both spellings of one server agree.
    // The probe looks at what is there and refuses a path that leads off the drive
    // or server its text names; links on the share itself are the server's to follow, as always.
    let share = |c: Checked| match (env.probe)(&c) {
        Probe::Folder => Ok(Reached::Share(c)),
        Probe::Missing | Probe::File => Err(Unreached::Missing),
        Probe::Device => Err(Unreached::Refused("refused", PathRefusal::Device.word(), None)),
        Probe::Elsewhere => Err(Unreached::Refused("refused", PathRefusal::LinkElsewhere.word(), None)),
        Probe::Unknown => Err(Unreached::Refused("refused", PathRefusal::UnknownFolder.word(), None)),
    };
    if let Ok(guard::Form::Share(_)) = guard::classify(dir) {
        return share(c);
    }
    match walk(&c, rules) {
        Ok(w) if w.is_folder() => Ok(Reached::Local(w)),
        Ok(_) | Err(WalkRefusal::Missing { .. } | WalkRefusal::NotAFolder) => Err(Unreached::Missing),
        Err(WalkRefusal::Network) => share(c),
        Err(WalkRefusal::Os(code)) => Err(Unreached::Refused("io", PathRefusal::UnknownFolder.word(), Some(code))),
        // A step that is not the one it was a moment ago (swapped while it was walked).
        Err(WalkRefusal::Changed) => Err(Unreached::Changed),
        Err(r) => Err(Unreached::Refused("refused", r.word(), None)),
    }
}

/// A folder `reach` refused, as a document: `what` says whose folder it is, `then` what was not
/// done; the guard's word in `error.state`, the folder in `error.path`.
fn unreached_doc(what: &str, dir: &Path, refused: (&'static str, &'static str, Option<u32>), then: &str) -> Doc {
    let (code, state, os) = refused;
    let d = Doc::fail(code, format!("{what} leads through a link, off this PC's own disks, or to something that cannot be walked now (error.state says which), so {then}.")).also("state", state).also("path", path_j(dir));
    match os {
        Some(c) => d.also("detail", core::os_words(&std::io::Error::from_raw_os_error(c as i32))),
        None => d,
    }
}

/// Each folder a plan renames in, reached right before the engine opens it:
/// for each, the folder the engine is handed (by the plan's key; the path walked). One that leads
/// through a link, off this PC's own disks, or to something that cannot be walked refuses the
/// whole apply (its state, the folder); one that is not there, or not the folder the plan was made
/// in (its identity, kept since plans record it), is `changed`, nothing renamed. With each
/// folder's path for the engine, the reaches themselves (each walk holding its folder), which the
/// run holds from then on (`hold`); nothing else of the person's is held.
type ReachedDirs = (HashMap<String, PathBuf>, Vec<(PathBuf, Reached)>);
fn reach_planned(env: &Env, plan: &PlanFile, folders: &[SavedFolder], rows: &[&SavedItem]) -> Result<ReachedDirs, Doc> {
    let recorded: HashMap<String, (u64, u128)> = folders.iter().map(|f| (plan::key(&f.dir), f.id)).collect();
    // A contract-1 plan with no item ids binds nothing to its folders: no junction passed.
    let strict = plan.contract == 1 && folders.is_empty() && rows.iter().all(|i| i.id.is_none());
    let mut at: HashMap<String, PathBuf> = HashMap::new();
    let mut reaches: Vec<(PathBuf, Reached)> = Vec::new();
    let mut changed: Vec<J> = Vec::new();
    for i in rows {
        let k = plan::key(&i.dir);
        if at.contains_key(&k) {
            continue;
        }
        let reached = if strict { reach_strict(env, env.places, &i.dir) } else { reach(env, env.places, &i.dir) };
        let why = match reached {
            Ok(r) => {
                at.insert(k.clone(), r.engine());
                let why = match recorded.get(&k) {
                    Some(want) if r.identity() != Some(*want) => Some("its folder is not the folder the plan was made in"),
                    _ => None,
                };
                reaches.push((r.engine(), r));
                why
            }
            Err(Unreached::Missing) => {
                at.insert(k, i.dir.clone());
                Some("its folder is no longer there")
            }
            Err(Unreached::Changed) => {
                at.insert(k, i.dir.clone());
                Some(NOT_THE_FOLDER)
            }
            Err(Unreached::Refused(code, state, os)) => return Err(unreached_doc("A folder of the plan", &i.dir, (code, state, os), "nothing was renamed")),
        };
        if let Some(why) = why {
            changed.push(J::obj(vec![("path", path_j(&i.dir)), ("why", J::from(why))]));
        }
    }
    if !changed.is_empty() {
        return Err(Doc::fail("changed", "Some items changed since the plan was made, so nothing was renamed. Make a new plan.".into()).also("items", changed));
    }
    Ok((at, reaches))
}

/// Every folder of batch `b` the engine may open, reached right before `undo` or `recover` runs:
/// its roots, each item's folder as the journal names it, and where the
/// journal's word puts each item's folder now, with every item at its new name and in its
/// temporary name. Judged exactly as `plan` judges a folder: first EVERY folder by the path
/// rule's text alone, on the person's servers only (`Env::places`: a server with a drive letter
/// mapped to it, one this logon session uses, the window's last folder; a batch file vouches for
/// no server, so no batch file can make the companion contact a server `plan` would refuse, and a
/// device form is refused by its text), and only then each one reached (local folders walked, a
/// share's folder probed). One that leads through a link, or to something that cannot be walked or
/// probed, refuses the batch, nothing changed; one that is not there (a drive away, a folder
/// renamed since) is the engine's to judge, as it always was. The engine opens the journal's own
/// text in its `\\?\` form (`fsx::long`): the walk ran on exactly that form.
///
/// Then the batch must be one this app wrote: on a volume that keeps file ids NOW (a folder
/// of it reached there gives an identity), every root there has its identity and every item in a
/// folder there its file id, as this app always records them; a batch without them is `damaged`
/// and nothing is contacted further. With every item proved by its id before it is touched
/// (`HandleMover`), a batch can name only files it renamed (the same user can still read ids and
/// forge a batch).
///
/// Returns the item folders reached (each walk holding its folder), for the run to hold (`hold`).
fn reach_batch(env: &Env, j: &Journal, b: &apply::Batch, then: &str) -> Result<Vec<(PathBuf, Reached)>, Doc> {
    // A batch with neither root nor item ids binds nothing to its folders: no junction passed.
    let strict = b.roots.iter().all(|r| r.id.is_none()) && b.items.iter().all(|i| i.id.is_none());
    let cur = if b.unfinished() { j.replay(b).0 } else { b.at.clone() };
    let tos: Vec<String> = b.items.iter().map(|i| i.to.clone()).collect();
    let temps: Vec<String> = b.items.iter().zip(&cur).map(|(i, c)| i.temp.clone().unwrap_or_else(|| c.clone())).collect();
    let mut dirs: Vec<PathBuf> = b.roots.iter().map(|r| r.dir.clone()).collect();
    dirs.extend(b.items.iter().map(|i| i.dir.clone()));
    for names in [&cur, &tos, &temps] {
        dirs.extend(apply::dirs_now(&b.items, names));
    }
    let mut seen: HashSet<String> = HashSet::new();
    dirs.retain(|d| seen.insert(plan::key(d)));
    // The text of every folder first: nothing is opened or contacted before all of them pass.
    for d in &dirs {
        if let Err(r) = guard::check_path(d, &cwd(), env.places) {
            return Err(unreached_doc("A folder of the batch", d, ("refused", r.word(), None), then));
        }
    }
    // The item folders as the journal names them and as its word puts them now (below a folder the
    // batch renamed, at that folder's name now): all held for the run.
    let mut item_dirs: HashSet<String> = b.items.iter().map(|i| plan::key(&i.dir)).collect();
    let run_now: HashSet<String> = apply::dirs_now(&b.items, &cur).iter().map(|d| plan::key(d)).collect();
    item_dirs.extend(run_now.iter().cloned());
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut kept: Vec<(PathBuf, Reached)> = Vec::new();
    let mut keeps_ids: Vec<PathBuf> = Vec::new();
    // Each root as reached now (its key, and the key of where the reach really is): it must be the
    // folder the batch recorded (its identity), and every item folder must be reached under it, or
    // the run would hold another folder than the one its paths lead to once a swap is undone.
    let mut roots_at: Vec<(String, String)> = Vec::new();
    let elsewhere = |d: &Path| Doc::fail("refused", format!("A folder of the batch is not the folder it renamed in now (replaced, moved, or reached through a link it was not), so {then}.")).also("state", "folder_changed").also("path", path_j(d));
    let under = |k: &str, top: &str| k == top || k.strip_prefix(top).is_some_and(|r| r.starts_with('\\'));
    for d in &dirs {
        let reached = if strict { reach_strict(env, env.places, d) } else { reach(env, env.places, d) };
        match reached {
            Ok(r) => {
                if r.identity().is_some() {
                    keeps_ids.push(d.clone());
                }
                let k = plan::key(d);
                if let Some(root) = b.roots.iter().find(|x| plan::key(&x.dir) == k) {
                    if root.id.is_some_and(|id| r.identity() != Some(id)) {
                        return Err(elsewhere(d));
                    }
                    roots_at.push((k.clone(), plan::key(&r.engine())));
                    kept.push((d.clone(), r));
                } else if item_dirs.contains(&k) {
                    // Under its own root by the batch's text (`apply::sound`): reached under that
                    // root as reached now.
                    if let Some((_, at)) = roots_at.iter().find(|(top, _)| under(&k, top))
                        && !under(&plan::key(&r.engine()), at)
                    {
                        return Err(elsewhere(d));
                    }
                    kept.push((d.clone(), r));
                }
            }
            Err(Unreached::Missing) => {
                if run_now.contains(&plan::key(d)) {
                    missing.push(d.clone());
                }
            }
            Err(Unreached::Changed) => return Err(Doc::fail("changed", format!("A folder of the batch changed while it was being reached, so {then}.")).also("path", path_j(d))),
            Err(Unreached::Refused(code, state, os)) => return Err(unreached_doc("A folder of the batch", d, (code, state, os), then)),
        }
    }
    // A folder the journal's word puts an item in now that was not there at that instant (swapped
    // away for a moment, shown live) is reached again, 20 ms apart, 1 s in all: held, its items'
    // looks by path see it; still not there, it is not (the engine leaves its items, and the
    // companion's undo keeps them to undo).
    let until = Instant::now() + Duration::from_secs(1);
    while !missing.is_empty() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
        let mut still: Vec<PathBuf> = Vec::new();
        for d in missing {
            match if strict { reach_strict(env, env.places, &d) } else { reach(env, env.places, &d) } {
                Ok(r) => {
                    let k = plan::key(&d);
                    if let Some((_, at)) = roots_at.iter().find(|(top, _)| under(&k, top))
                        && !under(&plan::key(&r.engine()), at)
                    {
                        return Err(elsewhere(&d));
                    }
                    kept.push((d, r));
                }
                Err(Unreached::Missing) => still.push(d),
                Err(Unreached::Changed) => return Err(Doc::fail("changed", format!("A folder of the batch changed while it was being reached, so {then}.")).also("path", path_j(&d))),
                Err(Unreached::Refused(code, state, os)) => return Err(unreached_doc("A folder of the batch", &d, (code, state, os), then)),
            }
        }
        missing = still;
    }
    // Ids where the volume keeps them: by the drive (or share) each folder is on.
    let volume = |p: &Path| p.components().next().map(|c| fold(&c.as_os_str().to_string_lossy())).unwrap_or_default();
    let id_volumes: HashSet<String> = keeps_ids.iter().map(|d| volume(d)).collect();
    let short = b.roots.is_empty() && b.items.iter().any(|i| id_volumes.contains(&volume(&i.dir)))
        || b.roots.iter().any(|r| r.id.is_none() && id_volumes.contains(&volume(&r.dir)))
        || b.items.iter().any(|i| i.id.is_none() && id_volumes.contains(&volume(&i.dir)));
    if short {
        return Err(Doc::fail("refused", format!("That batch's journal file lacks the file ids VibeRename always records on this drive, so it is not one VibeRename wrote; {then}.")).also("state", "damaged"));
    }
    Ok(kept)
}

/// The mover for `undo` and `recover` of batch `b` (`HandleMover`): every folder reached first
/// (`reach_batch`), the item folders no folder item of the batch lies above held for the run, and
/// each item to be its journaled file id before it is touched (a link entry only by that id; on a
/// volume without ids, by its name as the window goes).
fn batch_mover<'h>(env: &'h mut Env, j: &Journal, b: &apply::Batch, then: &str) -> Result<HandleMover<'h>, Doc> {
    let kept = reach_batch(env, j, b, then)?;
    // The batch's folders to rename, where the journal's word puts them now: held with DELETE
    // access, and renamed by that very handle when their turn comes.
    let cur = if b.unfinished() { j.replay(b).0 } else { b.at.clone() };
    let now = apply::dirs_now(&b.items, &cur);
    let renamed: HashSet<String> = b.items.iter().enumerate().filter(|(_, i)| i.is_dir).map(|(k, _)| plan::key(&now[k].join(&cur[k]))).collect();
    let held = hold(kept, &renamed, then)?;
    let expect = b.items.iter().map(|i| Expect { id: i.id, stamp: i.stamp.filter(|_| i.id.is_none()), is_dir: i.is_dir, link_ok: i.id.is_some() }).collect();
    Ok(HandleMover::new(&mut *env.hook, held, expect))
}

/// The date taken of every photo in the listing, read through the guard before the order or the
/// steps ask for it, so the scan's own read by name (the window's) never runs
/// here: one folder at a time, reached (`reach`) and let go once its files are read; each file
/// opened as itself by the walked folder's handle (`open_at`; on a share, `open_input` on the
/// checked folder and the listed name), so a link is never opened and nothing is reached through
/// a link swapped in on the way. A link entry, an online-only file, an item not in the plan and a
/// folder that cannot be reached get no date (the modified date stands in, as for a photo without
/// one).
fn read_dates(env: &Env, l: &Listing) {
    let mut by_folder: HashMap<u32, Vec<u32>> = HashMap::new();
    for (e, en) in l.entries.iter().enumerate() {
        if en.is_dir || !crate::exif::may_have_date(&en.name) {
            continue;
        }
        if en.in_source && scan::may_read_taken(en) {
            by_folder.entry(en.folder).or_default().push(e as u32);
        } else {
            l.set_taken(e as u32, None);
        }
    }
    for (f, entries) in by_folder {
        let dir = &l.folders[f as usize].path;
        let name = |e: u32| OsString::from(&l.entries[e as usize].name);
        match reach(env, env.places, dir) {
            Ok(Reached::Local(w)) => {
                for e in entries {
                    let t = w.folder().and_then(|h| guard::open_at(h, &name(e)).ok()).and_then(crate::exif::read_taken_from);
                    l.set_taken(e, t);
                }
            }
            Ok(Reached::Share(c)) => {
                for e in entries {
                    let file = guard::check_path(&c.shown().join(name(e)), &cwd(), env.places).ok().and_then(|f| guard::open_input(&f).ok());
                    l.set_taken(e, file.and_then(crate::exif::read_taken_from));
                }
            }
            Err(_) => entries.into_iter().for_each(|e| l.set_taken(e, None)),
        }
    }
}

// ---------- the person's files renamed by handle (the companion's mover) ----------
//
// The companion never renames by path (a test pins it by name: `the_companion_never_renames_by_path`;
// the window's mover is this one too: `WindowRun` below). Its engine
// calls (`rename_typed`, `undo`, `recover_to`) get `HandleMover`: every folder a batch renames in
// is reached by the guard's walk and HELD from the start, opened again as itself with no delete
// sharing (so neither it nor any folder above it can be renamed, deleted or swapped for a link),
// until the run ends or, for a folder the batch itself renames (and the folders below it), until
// that folder's own rename: renames run deepest folder first, so its items are done by then, and
// the holds at and below it go right before it is opened (as itself) and renamed. A folder that
// could not be reached at the start is opened step by step from the nearest held folder, each step
// as itself (FILE_OPEN_REPARSE_POINT: a link there is `folder_changed`, never followed), and held
// only while its items are renamed. The batch's file ids are the plan's (`rename_typed`'s `ids`),
// never read by path. Each item is opened RELATIVE to its held
// folder, one name, as itself, with DELETE access and full sharing; proved to be the very item
// (its 128-bit file id on the held folder's volume where the volume keeps ids, else its size and
// modified time; a link only where the plan saw that link); then renamed BY THAT HANDLE to its new
// name relative to the same held folder (`FileRenameInformation` with `RootDirectory`, never
// replacing: a name taken is `taken`; a case-only rename is the same file and goes through). On a
// share (the path rule's servers only) the held folder is opened by its path, links on the
// share being the server's to follow as always, and the new name is given under that folder's
// path; the item is still opened relative to the held folder and proved.

/// What `HandleMover` tells around each rename (`Env::hook`): nothing in the exe (`NoHook`). A test
/// refuses a rename before it is made (a locked file played), ends the run (a kill played), or
/// changes the disk before or after a rename (a folder swapped for a junction).
pub trait Hook {
    /// The run's batch is on disk and its log open; the second look for other batches comes next.
    fn begin(&mut self) {}
    fn before(&mut self, _from: &Path, _to: &Path) -> Result<(), RenameError> {
        Ok(())
    }
    fn after(&mut self, _from: &Path, _to: &Path) {}
}

/// The exe's hook: nothing.
pub struct NoHook;
impl Hook for NoHook {}

const OPT_DIRECTORY: u32 = 0x1; // FILE_DIRECTORY_FILE
const OPT_SYNC: u32 = 0x20; // FILE_SYNCHRONOUS_IO_NONALERT
const OPT_AS_ITSELF: u32 = 0x0020_0000; // FILE_OPEN_REPARSE_POINT
const OPT_NO_RECALL: u32 = 0x0040_0000; // FILE_OPEN_NO_RECALL
const SHARE_READ_WRITE: u32 = 1 | 2;
const ACCESS_TRAVERSE: u32 = 0x20;
const ACCESS_READ_ATTRIBUTES: u32 = 0x80;
const ACCESS_SYNC: u32 = 0x0010_0000;
const ACCESS_DELETE: u32 = 0x0001_0000;
const ATTR_DIRECTORY: u32 = 0x10;
const ATTR_REPARSE: u32 = 0x400;
const TAG_SURROGATE: u32 = 0x2000_0000;

/// One name that a relative open may take: not empty, at most 255 units, not `.` or `..`, no
/// separator, colon (a stream), wildcard or control character. A trailing dot or space and a
/// device name are names here (`x.`, `aux.c`: the window lists and renames them; a relative open
/// in the object manager's namespace takes them as they are).
fn one_name(u: &[u16]) -> bool {
    let bad = |c: u16| c < 32 || "\\/:*?\"<>|".encode_utf16().any(|b| b == c);
    !u.is_empty() && u.len() <= 255 && u != [46] && u != [46, 46] && !u.iter().any(|&c| bad(c))
}

/// Windows' error code for an NTSTATUS.
fn nt_code(status: i32) -> u32 {
    // SAFETY: a plain conversion of a status code.
    unsafe { windows_sys::Win32::Foundation::RtlNtStatusToDosError(status) }
}

/// `name` (one name, `one_name`) opened inside the folder `root` by that handle (`NtCreateFile`
/// with `RootDirectory`), with `access`, `share` and `options`; an empty name opens `root` itself
/// again (with the access and sharing given). Windows' error code otherwise.
fn open_rel(root: windows_sys::Win32::Foundation::HANDLE, name: &[u16], access: u32, share: u32, options: u32) -> Result<OwnedHandle, u32> {
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::NtCreateFile;
    use windows_sys::Win32::Foundation::{OBJ_CASE_INSENSITIVE, UNICODE_STRING};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    if !name.is_empty() && !one_name(name) {
        return Err(123);
    }
    let bytes = (name.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: name.as_ptr() as *mut u16 };
    let oa = OBJECT_ATTRIBUTES { Length: size_of::<OBJECT_ATTRIBUTES>() as u32, RootDirectory: root, ObjectName: &us, Attributes: OBJ_CASE_INSENSITIVE, SecurityDescriptor: std::ptr::null(), SecurityQualityOfService: std::ptr::null() };
    // SAFETY: plain data, filled by the call.
    let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut h: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
    // FILE_OPEN (1): never made, never replaced.
    // SAFETY: the name and attributes live across the call; the handle is owned below.
    let status = unsafe { NtCreateFile(&mut h, access | ACCESS_SYNC, &oa, &mut io, std::ptr::null(), 0x80, share, 1, options | OPT_SYNC, std::ptr::null(), 0) };
    if status < 0 {
        return Err(nt_code(status));
    }
    // SAFETY: a handle just made, owned by nothing else.
    Ok(unsafe { OwnedHandle::from_raw_handle(h as _) })
}

/// What an open handle says of itself: attributes, reparse tag, size, last write (FILETIME ticks)
/// and identity (volume serial, file id; None where the volume keeps no stable ids).
struct Look {
    attrs: u32,
    tag: u32,
    size: u64,
    modified: u64,
    created: u64,
    id: Option<(u64, u128)>,
}

/// How a handle's attributes and reparse tag are asked (`tag_info`; a test hands in a file system
/// that does not know the question).
type TagQuery = fn(windows_sys::Win32::Foundation::HANDLE) -> Result<(u32, u32), u32>;

/// Attributes and reparse tag (`FileAttributeTagInfo`), or Windows' error code.
fn tag_info(raw: windows_sys::Win32::Foundation::HANDLE) -> Result<(u32, u32), u32> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_TAG_INFO, FileAttributeTagInfo, GetFileInformationByHandleEx};
    // SAFETY: plain data, filled by the call on an open handle, the size given.
    unsafe {
        let mut t: FILE_ATTRIBUTE_TAG_INFO = std::mem::zeroed();
        if GetFileInformationByHandleEx(raw, FileAttributeTagInfo, (&mut t as *mut FILE_ATTRIBUTE_TAG_INFO).cast(), size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32) != 0 {
            Ok((t.FileAttributes, t.ReparseTag))
        } else {
            Err(windows_sys::Win32::Foundation::GetLastError())
        }
    }
}

impl Look {
    fn of(h: &OwnedHandle) -> Option<Look> {
        Look::with(h, tag_info)
    }

    /// `of` with the tag question given. FAT and exFAT do not know `FileAttributeTagInfo`
    /// (ERROR_INVALID_PARAMETER, or "not supported"): there the
    /// attributes are the basic information's and the tag none (those file systems keep no
    /// reparse points); attributes that still carry the reparse bit count as a link.
    fn with(h: &OwnedHandle, tag: TagQuery) -> Option<Look> {
        use windows_sys::Win32::Storage::FileSystem::{FILE_BASIC_INFO, FILE_STANDARD_INFO, FileBasicInfo, FileStandardInfo, GetFileInformationByHandleEx};
        let raw = h.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
        // SAFETY: plain data, filled by the calls on an open handle, each the size given.
        let (b, s) = unsafe {
            let mut b: FILE_BASIC_INFO = std::mem::zeroed();
            let mut s: FILE_STANDARD_INFO = std::mem::zeroed();
            let ok = GetFileInformationByHandleEx(raw, FileBasicInfo, (&mut b as *mut FILE_BASIC_INFO).cast(), size_of::<FILE_BASIC_INFO>() as u32) != 0
                && GetFileInformationByHandleEx(raw, FileStandardInfo, (&mut s as *mut FILE_STANDARD_INFO).cast(), size_of::<FILE_STANDARD_INFO>() as u32) != 0;
            if !ok {
                return None;
            }
            (b, s)
        };
        let (attrs, tag) = match tag(raw) {
            Ok((a, t)) => (a, if a & ATTR_REPARSE != 0 { t } else { 0 }),
            Err(1 | 50 | 87) => (b.FileAttributes, if b.FileAttributes & ATTR_REPARSE != 0 { TAG_SURROGATE } else { 0 }),
            Err(_) => return None,
        };
        Some(Look { attrs, tag, size: s.EndOfFile.max(0) as u64, modified: b.LastWriteTime.max(0) as u64, created: b.CreationTime.max(0) as u64, id: fsx::handle_identity(h) })
    }
    fn is_link(&self) -> bool {
        self.attrs & ATTR_REPARSE != 0 && self.tag & TAG_SURROGATE != 0
    }
    fn is_dir(&self) -> bool {
        self.attrs & ATTR_DIRECTORY != 0
    }
}

/// The open item `h` (opened with DELETE access) renamed to `name` (`FileRenameInformation`,
/// ReplaceIfExists false: a name taken is ERROR_ALREADY_EXISTS, never replaced): relative to the
/// held folder `root`, or, for a folder held on a share (`under` its NT path), under that path.
fn rename_by(h: &OwnedHandle, root: windows_sys::Win32::Foundation::HANDLE, under: Option<&[u16]>, name: &[u16]) -> Result<(), u32> {
    use windows_sys::Wdk::Storage::FileSystem::{FILE_RENAME_INFORMATION, FileRenameInformation, NtSetInformationFile};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    if !one_name(name) {
        return Err(123);
    }
    let full: Vec<u16> = match under {
        Some(p) => p.iter().copied().chain([u16::from(b'\\')]).chain(name.iter().copied()).collect(),
        None => name.to_vec(),
    };
    let header = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
    let size = header + (full.len() + 1) * 2;
    let mut buf = vec![0u64; size.div_ceil(8)];
    let info = buf.as_mut_ptr() as *mut FILE_RENAME_INFORMATION;
    // SAFETY: an 8-byte aligned buffer large enough for the header and the name with its NUL.
    unsafe {
        (*info).Anonymous.Flags = 0;
        (*info).RootDirectory = if under.is_some() { std::ptr::null_mut() } else { root };
        (*info).FileNameLength = (full.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(full.as_ptr(), std::ptr::addr_of_mut!((*info).FileName) as *mut u16, full.len());
    }
    // SAFETY: plain data, filled by the call.
    let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: the open item (DELETE access), a status block and the buffer of the size given.
    let status = unsafe { NtSetInformationFile(h.as_raw_handle() as _, &mut io, info as *const _, size as u32, FileRenameInformation) };
    if status < 0 { Err(nt_code(status)) } else { Ok(()) }
}

/// A folder the run holds (`HandleMover`): opened again as itself from the walk's handle (or, on a
/// share, by its checked path), traverse and attribute access, shared for reading and writing but
/// NOT for deleting, so it cannot be renamed, deleted or replaced while held, nor can any folder
/// above it (NTFS refuses to rename a folder with a handle open below it).
struct HeldDir {
    path: PathBuf,
    handle: OwnedHandle,
    /// Its volume serial where the volume keeps ids (`fsx::handle_identity`).
    serial: Option<u64>,
    /// On a share: its NT path (`\??\UNC\server\share\...`), under which a new name is given.
    nt: Option<Vec<u16>>,
    /// Held with DELETE access: a folder the batch renames, renamed by this very handle.
    delete: bool,
}

impl HeldDir {
    /// The folder a reach found (`reach`), held: a walked folder opened again through the walk's
    /// handle (an empty relative name: the same object, never by name); a share's folder by its
    /// checked path (the route the plan took). Windows' error code when it cannot be held (a
    /// sharing violation: someone holds it for deleting now).
    fn of(path: &Path, r: &Reached, renamed: bool) -> Result<HeldDir, u32> {
        use std::os::windows::ffi::OsStrExt;
        let access = ACCESS_TRAVERSE | ACCESS_READ_ATTRIBUTES | if renamed { ACCESS_DELETE } else { 0 };
        let (handle, nt) = match r {
            Reached::Local(w) => {
                let Some(f) = w.folder() else { return Err(5) };
                (open_rel(f.as_raw_handle() as _, &[], access, SHARE_READ_WRITE, OPT_DIRECTORY | OPT_AS_ITSELF)?, None)
            }
            Reached::Share(c) => {
                use std::os::windows::fs::OpenOptionsExt;
                const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
                let f = std::fs::OpenOptions::new().access_mode(access | ACCESS_SYNC).share_mode(SHARE_READ_WRITE).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(c.as_path()).map_err(|e| e.raw_os_error().unwrap_or(5) as u32)?;
                let v: Vec<u16> = c.as_path().as_os_str().encode_wide().collect();
                // `\\?\UNC\server\share\x` (or `\\?\Z:\x`, a mapped drive) as the object manager names it.
                let nt = if v.starts_with(&[92, 92, 63, 92]) { [92, 63, 63, 92].iter().copied().chain(v[4..].iter().copied()).collect() } else { return Err(123) };
                (OwnedHandle::from(f), Some(nt))
            }
        };
        let serial = fsx::handle_identity(&handle).map(|i| i.0);
        Ok(HeldDir { path: path.to_path_buf(), handle, serial, nt, delete: renamed })
    }

    fn raw(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.handle.as_raw_handle() as _
    }
}

/// What a batch item must be when its rename comes (`HandleMover`): its file id where the volume
/// keeps ids (the plan's, or the journal's), else its stamp (a file's size and modified time, a
/// folder's creation time: the plan's, or the journal's; none in an older
/// journal, which goes by name and kind); a folder or not; and whether a link at its name may be
/// it (only where the plan saw that very link entry, or the journal names its id: a link entry is
/// renamed itself, never what it leads to, as the window renames it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Expect {
    id: Option<u128>,
    stamp: Option<apply::Stamp>,
    is_dir: bool,
    link_ok: bool,
}

/// The second look for other batches, run once the batch is saved: Err ends the run there.
type Gate<'h> = Box<dyn FnMut() -> Result<(), String> + 'h>;

/// How long an apply's second look waits for a later batch over the same folders to yield to it.
const GATE_WAIT: Duration = Duration::from_secs(3);

/// A folder to open items from (`HandleMover::folder`): its handle, its volume serial, and on a
/// share the NT path new names go under.
type FolderAt = (windows_sys::Win32::Foundation::HANDLE, Option<u64>, Option<Vec<u16>>);

/// The companion's mover: every rename by handle, relative to a folder it holds (see above).
struct HandleMover<'h> {
    hook: &'h mut dyn Hook,
    /// The folders held for the whole run, by `plan::key` of the path the engine names them by.
    held: HashMap<String, HeldDir>,
    /// The folders below a held one opened for the folder being renamed in now: the held folder's
    /// key, and each step down (its name, its handle).
    chain: Option<(String, Vec<(OsString, OwnedHandle)>)>,
    /// What each batch item must be, by its index in the batch.
    expect: Vec<Expect>,
    gate: Option<Gate<'h>>,
}

impl<'h> HandleMover<'h> {
    fn new(hook: &'h mut dyn Hook, held: HashMap<String, HeldDir>, expect: Vec<Expect>) -> HandleMover<'h> {
        HandleMover { hook, held, chain: None, expect, gate: None }
    }

    /// The folder `dir` (as the engine names it) to open its items from: a held one, or one below
    /// the nearest held folder above it, opened step by step as itself (each step's handle kept
    /// while the engine stays in that folder, let go once it moves elsewhere). The handle, the
    /// volume serial and a share's NT path. `FOLDER_CHANGED` for a link or a file at a step, or a
    /// folder no held folder is above; Windows' error code for anything else.
    fn folder(&mut self, dir: &Path) -> Result<FolderAt, u32> {
        use std::os::windows::ffi::OsStrExt;
        let k = plan::key(dir);
        if let Some(h) = self.held.get(&k) {
            // Nothing below a held folder stays open while its own items are renamed (a folder
            // item there cannot be renamed with a handle open under it).
            self.chain = None;
            return Ok((h.raw(), h.serial, h.nt.clone()));
        }
        let Some((base_key, root, serial, depth, share)) = dir.ancestors().skip(1).find_map(|a| self.held.get(&plan::key(a)).map(|h| (plan::key(a), h.raw(), h.serial, h.path.components().count(), h.nt.clone()))) else {
            return Err(fsx::FOLDER_CHANGED);
        };
        let rest: Vec<OsString> = dir.components().skip(depth).map(|c| c.as_os_str().to_os_string()).collect();
        // On a share, the new name goes under the folder's path below the held one.
        let nt = share.map(|mut p| {
            for r in &rest {
                p.push(u16::from(b'\\'));
                p.extend(r.encode_wide());
            }
            p
        });
        if !matches!(&self.chain, Some((key, _)) if *key == base_key) {
            self.chain = Some((base_key, Vec::new()));
        }
        let steps = &mut self.chain.as_mut().expect("set above").1;
        // The steps already open that are on the way; the rest let go (deeper ones included).
        let same = steps.iter().zip(&rest).take_while(|(s, r)| s.0 == **r).count();
        steps.truncate(same);
        for name in &rest[same..] {
            let at = steps.last().map_or(root, |s| s.1.as_raw_handle() as _);
            let units: Vec<u16> = name.encode_wide().collect();
            let h = match open_rel(at, &units, ACCESS_TRAVERSE | ACCESS_READ_ATTRIBUTES, SHARE_READ_WRITE, OPT_DIRECTORY | OPT_AS_ITSELF) {
                Ok(h) => h,
                // A file where the folder should be (ERROR_DIRECTORY).
                Err(267) => return Err(fsx::FOLDER_CHANGED),
                Err(e) => return Err(e),
            };
            match Look::of(&h) {
                Some(l) if l.is_link() || !l.is_dir() => return Err(fsx::FOLDER_CHANGED),
                Some(_) => {}
                None => return Err(5),
            }
            steps.push((name.clone(), h));
        }
        let at = steps.last().map_or(root, |s| s.1.as_raw_handle() as _);
        Ok((at, serial, nt))
    }

    /// Is the open item `h` batch item `want`?
    fn proves(h: &OwnedHandle, want: &Expect, serial: Option<u64>) -> bool {
        let Some(l) = Look::of(h) else { return false };
        if (l.is_link() && !want.link_ok) || l.is_dir() != want.is_dir {
            return false;
        }
        match (want.id, l.id) {
            (Some(id), Some((vol, now))) => now == id && Some(vol) == serial,
            (Some(_), None) => false,
            (None, _) => want.stamp.is_none_or(|s| s.fits(want.is_dir, l.size, l.modified, l.created)),
        }
    }
}

impl Mover for HandleMover<'_> {
    /// Never by path: the engine names the item (`rename_item`); a rename without one is refused.
    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), RenameError> {
        self.rename_item(usize::MAX, from, to)
    }

    fn rename_item(&mut self, item: usize, from: &Path, to: &Path) -> Result<(), RenameError> {
        use std::os::windows::ffi::OsStrExt;
        self.hook.before(from, to)?;
        let err = |code: u32| RenameError { code };
        let (Some(dir), Some(name), Some(new)) = (from.parent(), from.file_name(), to.file_name()) else { return Err(err(123)) };
        if to.parent() != Some(dir) {
            return Err(err(123));
        }
        let want = *self.expect.get(item).ok_or(err(fsx::NOT_THE_ITEM))?;
        // A folder of the batch renamed: its own items (and everything below it) are done by now
        // (deepest folders first), so the holds below it go; its own hold (taken with DELETE access
        // from the start) is the handle it is renamed by, never let go before its rename.
        let mut own: Option<HeldDir> = None;
        if want.is_dir {
            let top = plan::key(from);
            own = self.held.remove(&top);
            self.held.retain(|k, _| !k.strip_prefix(top.as_str()).is_some_and(|r| r.starts_with('\\')));
            self.chain = None;
        }
        let (at, serial, nt) = self.folder(dir).map_err(err)?;
        let (name, new): (Vec<u16>, Vec<u16>) = (name.encode_wide().collect(), new.encode_wide().collect());
        // Shared for reading and writing, not deleting: from its proof to its rename nobody else can
        // rename, move or delete it (shown live: a folder renamed by another process in that gap
        // was then taken to its planned name from wherever it had been put).
        let h = match own {
            Some(held) if held.delete => held.handle,
            // A hold of its own without DELETE (another program had it open without delete sharing
            // at the start) goes first: VibeRename's own handle must not be what refuses the rename.
            other => {
                drop(other);
                open_rel(at, &name, ACCESS_DELETE | ACCESS_READ_ATTRIBUTES, SHARE_READ_WRITE, OPT_AS_ITSELF | OPT_NO_RECALL).map_err(err)?
            }
        };
        if !Self::proves(&h, &want, serial) {
            return Err(err(fsx::NOT_THE_ITEM));
        }
        rename_by(&h, at, nt.as_deref(), &new).map_err(err)?;
        drop(h);
        self.hook.after(from, to);
        Ok(())
    }

    fn begin(&mut self) -> Result<(), String> {
        self.hook.begin();
        match &mut self.gate {
            Some(g) => g(),
            None => Ok(()),
        }
    }
}

/// The folders a batch's renames go through: every one `HandleMover` holds from the start of the
/// run, a folder that is itself renamed by the batch (and those below it) included, until that
/// folder's own rename: renames run deepest folder first, so everything below a renamed folder is
/// done by then, and the mover lets go of it and of what is below it right before renaming it
/// (NTFS renames no folder with a handle open at or below it). `dirs` are the folders as reached
/// (their path as the engine names them, and the reach). Each is held (`HeldDir::of`); one that
/// cannot be held refuses the run.
fn hold(dirs: Vec<(PathBuf, Reached)>, renamed: &HashSet<String>, then: &str) -> Result<HashMap<String, HeldDir>, Doc> {
    let mut held = HashMap::new();
    for (path, r) in dirs {
        let k = plan::key(&path);
        if held.contains_key(&k) {
            continue;
        }
        match HeldDir::of(&path, &r, renamed.contains(&k)) {
            Ok(h) => {
                // Held now: the path walked again must reach this very folder (one swapped between
                // the walk and the hold is held where it went, while its path leads elsewhere).
                // From here neither it nor a folder above it can move, so the path stays its.
                let same = match &r {
                    Reached::Local(w) => w.rewalk().is_ok_and(|again| again.folder().and_then(|f| fsx::handle_identity(f)) == fsx::handle_identity(&h.handle)),
                    Reached::Share(c) => fsx::identity(c.as_path()).is_some_and(|id| Some(id) == fsx::handle_identity(&h.handle)) || fsx::handle_identity(&h.handle).is_none(),
                };
                if !same {
                    return Err(Doc::fail("changed", format!("A folder changed while it was being reached, so {then}.")).also("items", vec![J::obj(vec![("path", path_j(&path)), ("why", J::from(NOT_THE_FOLDER))])]));
                }
                held.insert(k, h);
            }
            Err(code) => {
                let os = std::io::Error::from_raw_os_error(code as i32);
                let (c, msg) = if matches!(code, 32 | 33) { ("busy", format!("A folder of the batch is held by another program for deleting or renaming, so {then}.")) } else { ("io", format!("A folder of the batch could not be held while renaming, so {then}.")) };
                return Err(Doc::fail(c, msg).also("path", path_j(&path)).also("detail", core::os_words(&os)));
            }
        }
        drop(r);
    }
    Ok(held)
}

// ---------- the window's renames by handle ----------
//
// The window renamed by path (Windows' move call on the full paths), so a folder swapped
// for a junction in the middle of a run led the rest of its renames elsewhere. Its mover now is
// `HandleMover` too (`apply::ByHandle` on `WindowRun`): when the run starts (`Mover::start`) every
// folder its items are in is opened by the path the window renames in, the person's own junctions
// followed as always (a folder moved to D: by a junction, a share, a mapped drive), and HELD as the
// companion holds its folders (no delete sharing: neither it nor a folder above it can be renamed
// or swapped while the run lasts; a folder the batch renames held with DELETE access and renamed by
// that handle); every item is then opened relative to its held folder, as itself, proved to be the
// item the batch records (its file id where this PC's volume keeps ids) and renamed by that handle.
// On another machine (the held folder's own final path is a `\\?\UNC\` one: a share, a mapped
// drive, a junction to a share) the new name is given under that final path, as the companion does
// on a share, and the item is proved by kind only (a server's listing ids and handle ids need not
// agree).

// Ordinary use first: only the folders of items that MOVE in this run are held; a
// folder that cannot be opened is not held and its items fail one by one with the words the window
// always gave (gone: "it is no longer there"; any other: Windows' own); a folder the batch renames
// that another program holds without delete sharing (a console standing in it) is held without
// DELETE, so only its own rename fails ("it is open in another program") and everything inside it
// is renamed as before. On FAT and exFAT (no file ids, no reparse points: no junction can be put in
// a folder's place there) the window renames by path as it always did.

/// The window's run of `HandleMover` (`apply::ByHandle`): no hook, its folders held by path at the
/// run's start (`hold`).
pub(crate) struct WindowRun {
    m: HandleMover<'static>,
    /// Folders that could not be opened at the start, by key, with Windows' error code.
    unheld: HashMap<String, u32>,
    /// Folders on FAT or exFAT, by key: renamed in by path by the window's own mover (`on_fat`), as the window always did.
    by_path: HashSet<String>,
    /// The file system's name of an open folder (`fs_name`; a test hands in "FAT32").
    fs_of: fn(&OwnedHandle) -> String,
}

/// The file system's name of the volume an open handle is on ("NTFS", "FAT32", "exFAT"; "" when
/// it cannot be read).
fn fs_name(h: &OwnedHandle) -> String {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    let mut name = [0u16; 64];
    // SAFETY: an open handle; only the file system's name is asked for, into a buffer of the length given.
    let ok = unsafe { GetVolumeInformationByHandleW(h.as_raw_handle() as _, std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), name.as_mut_ptr(), name.len() as u32) } != 0;
    if !ok {
        return String::new();
    }
    String::from_utf16_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(0)])
}

/// A FAT-family file system (FAT, FAT32, exFAT): no ids, no reparse points.
fn fat_family(fs: &str) -> bool {
    ["FAT", "FAT12", "FAT16", "FAT32", "EXFAT", "VFAT"].contains(&fs.to_ascii_uppercase().as_str())
}

impl WindowRun {
    pub(crate) fn new() -> WindowRun {
        // A hook with no state: the box of a zero-sized value allocates nothing.
        let hook: &'static mut NoHook = Box::leak(Box::new(NoHook));
        WindowRun { m: HandleMover::new(hook, HashMap::new(), Vec::new()), unheld: HashMap::new(), by_path: HashSet::new(), fs_of: fs_name }
    }

    /// Hold the folder of every item in `moving` (each batch item's folder as the run finds it is
    /// `dirs[i]`), a folder the batch renames with DELETE access where it can be, and expect each
    /// item as `items` records it. Nothing here ends the run: a folder that cannot be opened is
    /// remembered and its items fail one by one (`rename_item`).
    pub(crate) fn hold(&mut self, dirs: &[PathBuf], items: &[apply::Item], cur: &[String], moving: &[usize]) {
        let renamed: HashSet<String> = moving.iter().filter(|&&i| items[i].is_dir).map(|&i| plan::key(&dirs[i].join(&cur[i]))).collect();
        let mut remote: HashSet<String> = HashSet::new();
        for &i in moving {
            let d = &dirs[i];
            let k = plan::key(d);
            if self.m.held.contains_key(&k) || self.unheld.contains_key(&k) || self.by_path.contains(&k) {
                continue;
            }
            let wants_delete = renamed.contains(&k);
            let got = match HeldDir::by_path(d, wants_delete, SHARE_READ_WRITE) {
                // Someone has it open without delete sharing: held without DELETE, so only its own
                // rename meets that program.
                Err(32) if wants_delete => HeldDir::by_path(d, false, SHARE_READ_WRITE),
                r => r,
            };
            // Someone has it open WITH DELETE access: held sharing everything, so its
            // items are renamed as at HEAD (renames relative to the held handle still cannot be led
            // elsewhere; only the hold's guard against a swap is given up for this folder).
            let got = match got {
                Err(32) => HeldDir::by_path(d, false, SHARE_READ_WRITE | 4),
                r => r,
            };
            match got {
                Ok(h) if fat_family(&(self.fs_of)(&h.handle)) => {
                    self.by_path.insert(k);
                }
                Ok(h) => {
                    if h.nt.is_some() {
                        remote.insert(k.clone());
                    }
                    self.m.held.insert(k, h);
                }
                Err(code) => {
                    self.unheld.insert(k, if matches!(code, 2 | 3 | 267) { 3 } else { code });
                }
            }
        }
        self.m.expect = items.iter().zip(dirs).map(|(i, d)| Expect { id: i.id.filter(|_| !remote.contains(&plan::key(d))), stamp: i.stamp.filter(|_| i.id.is_none()), is_dir: i.is_dir, link_ok: true }).collect();
    }

    pub(crate) fn rename_item(&mut self, item: usize, from: &Path, to: &Path) -> Result<(), RenameError> {
        let k = from.parent().map(plan::key).unwrap_or_default();
        if let Some(&code) = self.unheld.get(&k) {
            return Err(RenameError { code });
        }
        self.m.rename_item(item, from, to)
    }

    /// Is `from`'s folder on FAT or exFAT (`by_path`): renamed in by path, by the window's own
    /// mover (`apply::ByHandle`), as the window always did.
    pub(crate) fn on_fat(&self, from: &Path) -> bool {
        from.parent().is_some_and(|d| self.by_path.contains(&plan::key(d)))
    }
}

impl HeldDir {
    /// The window's folder `path` held (`WindowRun::hold`): opened by its path in its `\\?\` form,
    /// a link on the way followed as the window always followed it, then held as `of` holds one,
    /// shared as `share` says (no delete sharing, but where another program has it open with
    /// DELETE access: `WindowRun::hold`). Not a folder: ERROR_DIRECTORY. Windows' error code when
    /// it cannot be opened.
    fn by_path(path: &Path, renamed: bool, share: u32) -> Result<HeldDir, u32> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, FILE_FLAG_BACKUP_SEMANTICS};
        let access = ACCESS_TRAVERSE | ACCESS_READ_ATTRIBUTES | if renamed { ACCESS_DELETE } else { 0 };
        let f = std::fs::OpenOptions::new().access_mode(access | ACCESS_SYNC).share_mode(share).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(fsx::verbatim(path)).map_err(|e| e.raw_os_error().unwrap_or(5) as u32)?;
        let handle = OwnedHandle::from(f);
        match Look::of(&handle) {
            Some(l) if l.is_dir() => {}
            Some(_) => return Err(267),
            None => return Err(5),
        }
        // Its own final path: on another machine `\\?\UNC\server\share\...`, as the object manager
        // names it `\??\UNC\server\share\...`. One that cannot be read is this PC's.
        let mut buf = vec![0u16; 32_768];
        // SAFETY: the open handle and a buffer of the length given; flags 0: the normalised DOS name.
        let n = unsafe { GetFinalPathNameByHandleW(handle.as_raw_handle() as _, buf.as_mut_ptr(), buf.len() as u32, 0) } as usize;
        let unc: Vec<u16> = r"\\?\UNC\".encode_utf16().collect();
        let nt = (n > 0 && n < buf.len() && buf[..n].starts_with(&unc)).then(|| [92, 63, 63, 92].iter().copied().chain(buf[4..n].iter().copied()).collect());
        let serial = fsx::handle_identity(&handle).map(|i| i.0);
        Ok(HeldDir { path: path.to_path_buf(), handle, serial, nt, delete: renamed })
    }
}

// ---------- the document ----------

/// An object, keys in the order given (core's `J`).
macro_rules! o {
    ($($k:literal : $v:expr),* $(,)?) => { J::obj(vec![$(($k, J::from($v))),*]) };
}

fn strs(v: &[&str]) -> J {
    J::Arr(v.iter().map(|s| J::from(*s)).collect())
}

/// A path exactly as it is (a name Rust cannot spell is flagged where it is listed: `lossy`).
fn path_j(p: &Path) -> J {
    J::Str(p.to_string_lossy().into_owned())
}

/// What a command came to, as the commands here build it: its result, its error (core's
/// `Failure`: a code, a fixed sentence, the data beside it), or both (`partial`). `body` hands it
/// to core as its `Outcome`.
struct Doc {
    result: Option<J>,
    /// Boxed: a `Result<Doc, Doc>` stays small (clippy's result_large_err).
    error: Option<Box<core::Failure>>,
}

impl Doc {
    fn ok(result: J) -> Doc {
        Doc { result: Some(result), error: None }
    }
    /// Not done (exit 1): `code` one of the contract's words, `message` one fixed sentence.
    fn fail(code: &'static str, message: String) -> Doc {
        Doc { result: None, error: Some(Box::new(core::Failure::new(code, message))) }
    }
    fn with(mut self, result: J) -> Doc {
        self.result = Some(result);
        self
    }
    /// A field of the error beside its sentence: `state` (a word help lists for VibeRename,
    /// `core::declared_state`), `path`, `value` (an argument as typed), `detail` (the engine's or
    /// Windows' own words), `items` (a list, objects in their own key order), `lossy`.
    fn also(mut self, key: &'static str, v: impl Into<J>) -> Doc {
        let Some(e) = &mut self.error else { return self };
        let text = |j: J| match j {
            J::Str(s) => s,
            other => serde_json::to_string(&other).unwrap_or_default(),
        };
        match (key, v.into()) {
            ("state", j) => {
                let s = text(j);
                e.state = core::declared_state(&APP, &s);
                debug_assert!(e.state.is_some(), "the state word {s} is not declared");
            }
            ("path", j) => e.path = Some(text(j)),
            ("value", j) => e.value = Some(text(j)),
            // The engine's words as data, without the advice its sentences give a person at the
            // window ("check it in Explorer", "Remove it, then try again").
            ("detail", j) => e.detail = Some(text(j).replace("; check it in Explorer", "").replace(" Remove it, then try again", "")),
            ("items", J::Arr(v)) => e.items = v,
            ("items", j) => e.items = vec![j],
            ("lossy", J::Bool(b)) => e.lossy |= b,
            _ => debug_assert!(false, "no error field {key}"),
        }
        self
    }
}

/// A failure in core's words (a late usage error, a refused `@file`) as what a command came to.
impl From<core::Failure> for Doc {
    fn from(f: core::Failure) -> Doc {
        Doc { result: None, error: Some(Box::new(f)) }
    }
}

/// A usage error a command finds itself (exit 2): core's form, the app's sentence.
impl From<core::Usage> for Doc {
    fn from(u: core::Usage) -> Doc {
        Doc::from(core::Failure::from(u))
    }
}

// ---------- the steps ----------

/// The step kinds as `--steps` names them (`rules::KINDS`' order, the stored `kind` words).
pub const KIND_NAMES: [&str; 9] = ["replace", "insert", "remove", "case", "number", "date", "cleanup", "extension", "template"];

/// The most digits a Number step pads to (the window's own limit, controller.rs `step_text`).
pub const MAX_DIGITS: u32 = 18;

/// Why steps were refused: one fixed sentence, and the text at fault in a key of its own
/// (`value`: what the caller wrote; `detail`: the app's or the parser's words about it).
pub type Refusal = (String, Option<(&'static str, String)>);

/// `--steps`: a JSON array of steps in the form the app stores them (`rules::Step`). A field
/// left out takes the value a new step of that kind has in the window (`Step::new`), so the
/// stored form is taken as it is and a short one works too; a field the kind does not have is
/// refused (a typo would otherwise do nothing, silently), and so is a value past the window's
/// own limits (never clamped).
pub fn parse_steps(text: &str) -> Result<Vec<Step>, Refusal> {
    let v: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| ("The steps are not valid JSON.".to_string(), Some(("detail", e.to_string()))))?;
    let Some(list) = v.as_array() else {
        return Err(("The steps must be a JSON array of step objects, like [{\"kind\":\"replace\",\"find\":\"IMG_\",\"with\":\"Trip \"}].".into(), None));
    };
    list.iter().enumerate().map(|(i, s)| step_from(i + 1, s)).collect()
}

fn step_from(n: usize, v: &serde_json::Value) -> Result<Step, Refusal> {
    let Some(given) = v.as_object() else { return Err((format!("Step {n} is not a JSON object."), None)) };
    let Some(kind) = given.get("kind").and_then(|k| k.as_str()) else {
        return Err((format!("Step {n} has no \"kind\" (one of {}).", KIND_NAMES.join(", ")), None));
    };
    let Some(k) = KIND_NAMES.iter().position(|x| *x == kind) else {
        return Err((format!("Step {n} has a kind VibeRename does not have (it has {}).", KIND_NAMES.join(", ")), Some(("value", kind.to_string()))));
    };
    let kind = KIND_NAMES[k];
    let mut full = serde_json::to_value(Step::new(k)).map_err(|e| ("A step could not be read.".to_string(), Some(("detail", e.to_string()))))?;
    let Some(fields) = full.as_object_mut() else { return Err(("A step could not be read.".into(), None)) };
    for (key, value) in given {
        if !fields.contains_key(key) {
            let have: Vec<&str> = fields.keys().map(|k| k.as_str()).collect();
            return Err((format!("Step {n} ({kind}) has a field a {kind} step does not have; its fields are {}.", have.join(", ")), Some(("value", key.clone()))));
        }
        fields.insert(key.clone(), value.clone());
    }
    let step: Step = serde_json::from_value(full).map_err(|e| (format!("Step {n} ({kind}) has a field of the wrong type or with a value it cannot take."), Some(("detail", e.to_string()))))?;
    if let rules::Rule::Number { digits, .. } = &step.rule
        && *digits > MAX_DIGITS
    {
        return Err((format!("Step {n} (number): digits goes from 0 to {MAX_DIGITS}, as in the window."), Some(("value", digits.to_string()))));
    }
    Ok(step)
}

/// The steps ready to run, as the window runs them: a step that is off does nothing, with or
/// without a problem. One that is on and cannot work (a broken regular expression, an unknown
/// template field) is an error here, where the window would show it on the step and skip it:
/// nobody is there to see the step card.
fn compile(steps: &[Step]) -> Result<Vec<rules::Compiled>, Refusal> {
    let mut out = Vec::with_capacity(steps.len());
    for (i, s) in steps.iter().enumerate() {
        match s.compile() {
            Ok(c) => out.push(c),
            Err(e) if s.enabled => return Err((format!("Step {} cannot work as written: its regular expression or template is not valid.", i + 1), Some(("detail", e)))),
            Err(_) => {}
        }
    }
    Ok(out)
}

/// A refusal of steps as a document: `usage` for --steps, `refused` for a saved preset's.
fn refusal(r: Refusal, code: &'static str) -> Doc {
    let (message, extra) = r;
    if code == "usage" {
        let d = Doc::from(core::usage(&APP, None, &message, None));
        return match extra {
            Some((k, v)) => d.also(k, v),
            None => d,
        };
    }
    // A saved preset's step: the app's words about it, with what is at fault, in detail.
    let detail = match extra {
        Some((_, v)) => format!("{message} ({v})"),
        None => message,
    };
    Doc::fail(code, "The preset cannot be used: one of its steps cannot work.".into()).also("detail", detail)
}

/// The saved presets, read only (prefs.json is the window's; nothing here writes it), through
/// the capped input reader (a regular file of at most PREFS_CAP bytes), never the window's
/// store. No file yet: no presets.
fn presets(env: &Env) -> Result<Vec<crate::Preset>, Doc> {
    let file = env.config.join("prefs.json");
    let unread = |code: &'static str, state: &str| Doc::fail(code, "VibeRename's settings file (prefs.json) could not be read, so the presets are not known.".into()).also("state", state).also("path", path_j(&file));
    let bytes = match read_own(&env.config, &[], "prefs.json", PREFS_CAP) {
        Ok(b) => b,
        Err(Unread::Missing) => return Ok(Vec::new()),
        Err(Unread::Io(e)) => return Err(unread("io", "unreadable").also("detail", core::os_words(&e))),
        Err(Unread::Refused(word)) => return Err(unread("refused", "unreadable").also("detail", word)),
    };
    serde_json::from_slice::<Prefs>(&bytes).map(|p| p.presets).map_err(|e| unread("io", "damaged").also("detail", e.to_string()))
}

// ---------- plans ----------

#[derive(Serialize, Deserialize)]
struct PlanFile {
    app: String,
    contract: u32,
    id: String,
    /// Unix seconds.
    made: u64,
    /// History's place for the batch (`controller::source_label`, as the window writes it).
    label: String,
    ready: bool,
    source: SavedSource,
    view: SavedView,
    steps: Vec<Step>,
    items: Vec<SavedItem>,
    #[serde(default)]
    unreadable: Vec<PathBuf>,
    /// The folders it renames in, each with its identity when the plan was made (the plan
    /// binds what its target looked like): `apply` walks each again and renames nothing when one
    /// is not that folder now. Absent in plans made before it was kept: those are walked all the
    /// same, and judged by their items' file ids alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folders: Vec<SavedFolder>,
    /// The rows `--exclude` left out, each with its identity: `apply` works the plan out again with
    /// exactly these left out. Absent in plans made before it was kept (with rows left out,
    /// such a plan no longer works out the same: `changed`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    excluded: Vec<SavedExclusion>,
}

/// A folder a plan renames in, as the walk found it when the plan was made.
#[derive(Serialize, Deserialize)]
struct SavedFolder {
    /// As the plan's items name it (`SavedItem::dir`).
    dir: PathBuf,
    /// Its volume serial and file id (`fsx::handle_identity`, through the walk's handle).
    id: (u64, u128),
}

#[derive(Serialize, Deserialize)]
struct SavedSource {
    folder: Option<PathBuf>,
    items: Vec<PathBuf>,
    subfolders: bool,
}

#[derive(Serialize, Deserialize)]
struct SavedView {
    what: What,
    filter: String,
    sort: SortKey,
    descending: bool,
    hidden: bool,
}

/// One row of the preview, with what `apply` checks it against.
#[derive(Serialize, Deserialize, Clone)]
struct SavedItem {
    /// Its folder now, and once the plan is applied (a renamed folder above moves it).
    dir: PathBuf,
    final_dir: PathBuf,
    from: String,
    to: String,
    is_dir: bool,
    /// rename, unchanged, conflict or invalid.
    status: String,
    #[serde(default)]
    note: String,
    size: u64,
    modified: u64,
    /// Its file id when the plan was made (`fsx::ids`; None where the volume keeps none).
    #[serde(default)]
    id: Option<u128>,
    #[serde(default)]
    lossy: bool,
    /// Why a row renames or keeps its name in a way `status` does not say (`row_flag`):
    /// `no_exif`, `online_only`, `link`, `left_out`. Absent in contract 1's plans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    flag: Option<String>,
}

fn plans_dir(env: &Env) -> PathBuf {
    env.local_data.join("plans")
}

fn now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis()
}

/// `<ms since 1970, 15 digits>-<process id, 5 digits>`: digits and one dash, so no separator, dot
/// or drive can be in it (checked before an id goes near the file system).
fn is_plan_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 21 && b[15] == b'-' && b.iter().enumerate().all(|(i, c)| i == 15 || c.is_ascii_digit())
}

/// The time in a plan id (ms since 1970); the cutoff for plans PLAN_DAYS old.
fn plan_time(id: &str) -> Option<u128> {
    id.get(..15)?.parse().ok()
}

fn plan_cutoff() -> u128 {
    now_ms().saturating_sub(u128::from(PLAN_DAYS) * 86_400_000)
}

/// The journal's batch ids: `<ms, 15 digits>-<5 digits>-<3 digits>` (apply.rs `new_id`).
fn is_batch_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 25 && b[15] == b'-' && b[21] == b'-' && b.iter().enumerate().all(|(i, c)| i == 15 || i == 21 || c.is_ascii_digit())
}

/// The plan id a file of the plans folder belongs to: `<id>.json`, `<id>.applied`, `<id>.lock`,
/// or a mark's leftover temporary file `<id>.applied.<pid>-<n>.tmp` (written by builds before the
/// marks went through the held folder's writer); None for anything else.
fn plan_file_id(name: &str) -> Option<&str> {
    if let Some(id) = name.strip_suffix(".json").or_else(|| name.strip_suffix(".applied")).or_else(|| name.strip_suffix(".lock")) {
        return Some(id);
    }
    let (mark, tail) = name.strip_suffix(".tmp")?.rsplit_once('.')?;
    let (pid, n) = tail.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(pid) && digits(n)).then_some(())?;
    mark.strip_suffix(".applied")
}

/// Plans, their applied marks, and the marks' leftover locks and temporary files, made more than
/// PLAN_DAYS ago go, by the time in their id (a lock still held cannot be removed and stays), and
/// a temporary file of the held folder's writer left by a process killed mid-write (`~<12 hex
/// digits>.tmp`) once it is a day old. All through the folder held as itself (`OwnFolder::prune`:
/// each file opened as itself by the folder's handle and judged again there; a link, a folder or
/// anything else is left alone).
fn prune_plans(plans: &OwnFolder) {
    let cutoff = plan_cutoff();
    let old = |n: &OsStr| n.to_str().and_then(plan_file_id).is_some_and(|id| is_plan_id(id) && plan_time(id).is_some_and(|ms| ms < cutoff));
    let _ = plans.prune(&old, Duration::ZERO);
    prune_own_temps(plans);
}

/// The held folder writer's temporary files (`OwnFolder::write`: `~<12 hex digits>.tmp`) left by a
/// process killed mid-write, once a day old, through the folder held as itself (`OwnFolder::prune`:
/// plain files only, each judged again through its own handle). No other name is touched.
fn prune_own_temps(folder: &OwnFolder) {
    let _ = folder.prune(&|n: &OsStr| n.to_str().is_some_and(own_temp_name), Duration::from_secs(86_400));
}

/// `~` and 12 hex digits, then `.tmp`: the held folder writer's temporary name.
fn own_temp_name(s: &str) -> bool {
    s.len() == 17 && s.starts_with('~') && s.ends_with(".tmp") && s[1..13].bytes().all(|b| b.is_ascii_hexdigit())
}

/// A plan as this app writes it: its own id, every folder a full path without `.` or `..`, for a
/// row to rename an old name that is one name (`apply::journal_name`) and a good new one. Any
/// other file is not taken (damaged, or not a plan). A row that keeps its name may hold one Windows
/// does not allow (`12:30.jpg`, made by another system): it is listed, never renamed.
fn sound_plan(p: &PlanFile) -> bool {
    let plain = |d: &Path| d.is_absolute() && !d.components().any(|c| matches!(c, std::path::Component::CurDir | std::path::Component::ParentDir));
    p.app == APP_NAME
        && PLAN_FORMATS.contains(&p.contract)
        && is_plan_id(&p.id)
        && p.items.iter().all(|it| {
            plain(&it.dir)
                && ["rename", "unchanged", "conflict", "invalid"].contains(&it.status.as_str())
                && (it.status != "rename" || (apply::journal_name(&it.from) && it.to != it.from && names::name_problem(&it.to).is_none()))
        })
}

fn status_word(s: Status) -> &'static str {
    match s {
        Status::Ok | Status::Fallback | Status::Online => "rename",
        Status::Unchanged | Status::Excluded => "unchanged",
        Status::Conflict => "conflict",
        Status::Invalid => "invalid",
    }
}

/// A row's flag (`SavedItem::flag`): a date taken was asked for and the modified date stood in
/// (no EXIF date, an online-only file not opened, or a link: never opened, as that would open
/// what it leads to), or the row was left out (`--exclude`).
fn row_flag(s: Status, link: bool) -> Option<String> {
    match s {
        Status::Fallback if link => Some("link".into()),
        Status::Fallback => Some("no_exif".into()),
        Status::Online => Some("online_only".into()),
        Status::Excluded => Some("left_out".into()),
        _ => None,
    }
}

/// The first `limit` of `items` (every list that grows with the input is capped), and how
/// many there were.
fn capped(items: Vec<J>, limit: usize) -> (J, usize) {
    let total = items.len();
    (J::Arr(items.into_iter().take(limit).collect()), total)
}

/// The rows of a plan that `--show` keeps: every row, the renames, or the problems.
fn shown_row(show: &str, status: &str) -> bool {
    match show {
        "renames" => status == "rename",
        "problems" => status == "conflict" || status == "invalid",
        _ => true,
    }
}

/// Each `--exclude` path as the row it names, matched by the file system's identity (volume
/// serial and file id), not by its spelling: the window's row tick. A path that is no row of this
/// listing (as filtered) is a usage error; one file that is several rows (hard links in the
/// listing) is refused, as it cannot say which. On a volume without file ids (FAT, exFAT) the
/// row is matched by its full path, case-blind.
fn exclusions(given: &[&OsStr], env: &Env, l: &Listing, order: &[u32]) -> Result<HashSet<u32>, Doc> {
    let mut out = HashSet::new();
    if given.is_empty() {
        return Ok(out);
    }
    let ids = Identities::of(l, order);
    for raw in given {
        let path = plan_path(env, "--exclude", raw)?;
        // The entry itself, as the rows are keyed: a link given is that link's row, not its target's.
        let rows: Vec<u32> = match fsx::own_identity(path.as_path()).and_then(|id| ids.by_id.get(&id)) {
            Some(v) => v.clone(),
            None => ids.by_key.get(&plan::key(&engine(&path))).copied().into_iter().collect(),
        };
        match rows.as_slice() {
            [] => return Err(Doc::from(core::usage(&APP, None, "An --exclude path is not one of the items this plan lists.", Some(raw)))),
            [e] => {
                out.insert(*e);
            }
            many => {
                let items: Vec<J> = many.iter().map(|&e| path_j(&l.path(e))).collect();
                return Err(Doc::fail("refused", "An --exclude path is the same file as several items of this plan (hard links), so it cannot say which to leave out; nothing was planned.".into())
                    .also("state", "ambiguous")
                    .also("value", raw.to_string_lossy().into_owned())
                    .also("items", items));
            }
        }
    }
    Ok(out)
}

/// The rows of a listing (as filtered) by the file system's identity (volume serial and file id,
/// one listing of ids per folder) and by their full path (case-blind): what `--exclude` and a
/// plan's saved exclusions are matched against.
struct Identities {
    by_id: HashMap<(u64, u128), Vec<u32>>,
    by_key: HashMap<String, u32>,
    of: HashMap<u32, (u64, u128)>,
}

impl Identities {
    fn of(l: &Listing, order: &[u32]) -> Identities {
        // Per listed folder: its volume serial and its entries' file ids by folded name.
        type Ids = (Option<u64>, Option<HashMap<String, u128>>);
        let mut folders: HashMap<u32, Ids> = HashMap::new();
        let mut out = Identities { by_id: HashMap::new(), by_key: HashMap::new(), of: HashMap::new() };
        for &e in order {
            let en = &l.entries[e as usize];
            let dir = &l.folders[en.folder as usize].path;
            let (vol, ids) = folders.entry(en.folder).or_insert_with(|| (fsx::identity(dir).map(|v| v.0), fsx::ids(dir).map(|v| v.into_iter().map(|(n, id)| (fold(&n), id)).collect())));
            if let (Some(vol), Some(id)) = (*vol, ids.as_ref().and_then(|m| m.get(&fold(&en.name)))) {
                out.by_id.entry((vol, *id)).or_default().push(e);
                out.of.insert(e, (vol, *id));
            }
            out.by_key.insert(plan::key(&l.path(e)), e);
        }
        out
    }
}

/// A row a plan left out (`--exclude`), as saved in the plan so `apply` can work the plan out again:
/// its folder and name, and its identity (volume serial, file id) where the volume keeps ids.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct SavedExclusion {
    dir: PathBuf,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<(u64, u128)>,
}

/// A plan's saved exclusions as the rows they are now: each matched by its identity where it has
/// one, else by its full path, to exactly one row of the listing (as filtered). One that matches
/// no row or several is `changed`: the plan cannot be worked out again as it was made.
fn saved_exclusions(saved: &[SavedExclusion], l: &Listing, order: &[u32]) -> Result<HashSet<u32>, Doc> {
    let mut out = HashSet::new();
    if saved.is_empty() {
        return Ok(out);
    }
    let ids = Identities::of(l, order);
    let mut gone: Vec<J> = Vec::new();
    for s in saved {
        let rows: Vec<u32> = match s.id {
            Some(id) => ids.by_id.get(&id).cloned().unwrap_or_default(),
            None => ids.by_key.get(&plan::key(&s.dir.join(&s.name))).copied().into_iter().collect(),
        };
        match rows.as_slice() {
            [e] if out.insert(*e) => {}
            _ => gone.push(o! { "path": path_j(&s.dir.join(&s.name)), "why": "an item the plan left out is not one row of the listing now" }),
        }
    }
    if !gone.is_empty() {
        return Err(Doc::fail("changed", "Some items changed since the plan was made, so nothing was renamed. Make a new plan.".into()).also("items", gone));
    }
    Ok(out)
}

fn parse_what(s: &str) -> Option<What> {
    match s {
        "files" => Some(What::Files),
        "folders" => Some(What::Folders),
        "both" => Some(What::Both),
        _ => None,
    }
}

fn parse_sort(s: &str) -> Option<SortKey> {
    match s {
        "name" => Some(SortKey::Name),
        "modified" => Some(SortKey::Modified),
        "taken" => Some(SortKey::Taken),
        "size" => Some(SortKey::Size),
        "extension" => Some(SortKey::Extension),
        _ => None,
    }
}

/// A scan's error as a document: a fixed sentence for its kind; the path in `path`, the
/// engine's words in `detail`.
fn scan_error(e: &str, at: &Path) -> Doc {
    let (code, message) = if e.starts_with(scan::NO_FOLDER) {
        ("not_found", "There is no folder there.".to_string())
    } else if e.starts_with(scan::NO_DISK) {
        ("not_found", "There is no disk in that drive.".to_string())
    } else if e.starts_with("More than") {
        ("refused", format!("More than {} items: pick a smaller folder or fewer items.", scan::group(scan::MAX_ITEMS)))
    } else if e.starts_with("None of") {
        ("not_found", "None of the paths given could be read (gone, or not reachable).".to_string())
    } else if e.contains("cannot read") {
        ("refused", "That folder has a character in its name VibeRename cannot read.".to_string())
    } else {
        ("io", "That folder could not be read.".to_string())
    };
    let d = Doc::fail(code, message).also("path", path_j(at));
    let d = if e.contains("cannot read") { d.also("state", "unreadable_name") } else { d };
    d.also("detail", e)
}

/// plan's `summary`: counts only, no outside text.
fn plan_summary(rename: usize, unchanged: usize, left_out: usize, conflict: usize, invalid: usize, ready: bool) -> String {
    let left = if left_out > 0 { format!(" ({left_out} left out)") } else { String::new() };
    let head = format!("{rename} will be renamed, {unchanged} keep their names{left}, {conflict} clash with another name, {invalid} have a name Windows refuses or are not renamed here.");
    if ready { format!("{head} Ready to apply; nothing was renamed yet.") } else { format!("{head} Not ready to apply; nothing was renamed.") }
}

fn plan_cmd(p: &core::Parsed, call: &core::Call, env: &Env) -> Result<Doc, Doc> {
    let bad = |s: &str| Doc::from(core::usage(&APP, None, s, None));
    // The words core took from the table's lists (`--what`, `--sort`, `--show`, defaults its own).
    let what = p.word("--what").and_then(parse_what);
    let sort = p.word("--sort").and_then(parse_sort).unwrap_or(SortKey::Name);
    let filter = p.str("--filter")?.unwrap_or("").to_string();
    let show = p.word("--show").unwrap_or("all");
    let limit = limit(p, ITEMS_LIMIT);
    let (subfolders, hidden, descending) = (p.flag("--subfolders"), p.flag("--hidden"), p.flag("--descending"));
    // Exactly one of the two (core's `one_of`). --steps: the JSON, or @file read by core's reader.
    let steps_given = p.text("--steps");
    let steps: Vec<Step> = match (steps_given, p.str("--preset")?) {
        (Some(s), _) => parse_steps(&call.read_json("--steps", s, INPUT_CAP)?).map_err(|r| refusal(r, "usage"))?,
        (None, None) => return Err(bad("plan needs one of --steps or --preset.")),
        (None, Some(name)) => {
            let all = presets(env)?;
            match all.into_iter().find(|x| fold(&x.name) == fold(name)) {
                Some(x) => x.steps,
                None => return Err(Doc::fail("not_found", format!("There is no preset by that name ({EXE} presets lists them).")).also("value", name)),
            }
        }
    };
    let compiled = compile(&steps).map_err(|r| refusal(r, if steps_given.is_some() { "usage" } else { "refused" }))?;

    // What to rename, as the window takes a drop or Explorer's Send to: one folder opens it,
    // anything else is the list itself, shown as what it is unless --what says otherwise.
    // Every path through the path rule first (text, then not the app's own); only then is any
    // of them asked what it is (`env.probe`), and the engine gets their plain form.
    let given: Vec<Checked> = p.args.iter().map(|a| plan_path(env, "given", a)).collect::<Result<_, _>>()?;
    let mut dirs = 0;
    for (c, raw) in given.iter().zip(&p.args) {
        match (env.probe)(c) {
            Probe::Folder => dirs += 1,
            Probe::Device => return Err(path_refused("given", raw, PathRefusal::Device)),
            Probe::Elsewhere => return Err(path_refused("given", raw, PathRefusal::LinkElsewhere)),
            // What it is could not be asked (no access, a share that does not answer): refused,
            // never taken for fine.
            Probe::Unknown => return Err(path_refused("given", raw, PathRefusal::UnknownFolder)),
            Probe::File | Probe::Missing => {}
        }
    }
    let paths: Vec<PathBuf> = given.iter().map(engine).collect();
    let source = if paths.len() == 1 && dirs == 1 {
        Source::Folder { path: paths[0].clone(), subfolders }
    } else {
        if subfolders {
            return Err(bad("--subfolders goes with one folder only, not with a list of items."));
        }
        Source::Items(paths.clone())
    };
    let what = what.unwrap_or(match &source {
        Source::Folder { .. } => What::Files,
        Source::Items(_) if dirs == 0 => What::Files,
        Source::Items(_) if dirs == paths.len() => What::Folders,
        Source::Items(_) => What::Both,
    });
    let view = ViewOpts { what, filter: filter.clone(), show_hidden: hidden, sort, asc: !descending };
    let given_out = p.texts("--exclude");
    let d = derive(env, &source, &view, compiled, Leave::Given(&given_out), &paths[0], "nothing was planned")?;

    let dir = plans_dir(env);
    let Some(plans) = plans_folder(env, true)? else { return Err(own_refused("plans", &dir, WalkRefusal::Missing { at: 0 })) };
    prune_plans(&plans);
    let id = format!("{:015}-{:05}", now_ms(), std::process::id() % 100_000);
    let file = dir.join(format!("{id}.json"));
    let (folder_src, list_src) = match &source {
        Source::Folder { path, .. } => (Some(path.clone()), Vec::new()),
        Source::Items(v) => (None, v.clone()),
    };
    let saved = PlanFile {
        app: APP_NAME.into(),
        contract: CONTRACT,
        id: id.clone(),
        made: (now_ms() / 1000) as u64,
        label: d.label,
        ready: d.ready,
        source: SavedSource { folder: folder_src, items: list_src, subfolders },
        view: SavedView { what, filter, sort, descending, hidden },
        steps,
        items: d.items,
        unreadable: d.unreadable,
        folders: d.folders,
        excluded: d.excluded,
    };
    let body = serde_json::to_vec_pretty(&saved).map_err(|e| Doc::fail("io", "The plan could not be saved.".into()).also("detail", e.to_string()))?;
    if body.len() as u64 > PLAN_CAP {
        return Err(Doc::fail("refused", "This plan is too big to be saved; plan a smaller folder or fewer items.".into()));
    }
    // Written whole by the held folder's writer (never replacing: the id is new).
    plans.write(&format!("{id}.json"), &body, false).map_err(|e| Doc::fail("io", "The plan could not be saved.".into()).also("path", path_j(&dir)).also("detail", at_words(&e)))?;

    let count = |w: &str| saved.items.iter().filter(|i| i.status == w).count();
    let folder = match &source {
        Source::Folder { path, .. } => Some(path_j(path)),
        Source::Items(_) => d.folder.map(|f| path_j(&f)),
    };
    let shown: Vec<J> = saved
        .items
        .iter()
        .filter(|i| shown_row(show, &i.status))
        .map(|i| {
            let mut v = vec![
                ("from", path_j(&i.dir.join(&i.from))),
                ("to", path_j(&i.final_dir.join(&i.to))),
                ("status", J::from(i.status.as_str())),
                ("flag", J::from(i.flag.clone())),
                ("note", if i.note.is_empty() { J::Null } else { J::from(i.note.as_str()) }),
            ];
            if i.lossy {
                v.push(("lossy", J::Bool(true)));
            }
            J::obj(v)
        })
        .collect();
    let (items, items_total) = capped(shown, limit);
    let (unreadable, unreadable_total) = capped(saved.unreadable.iter().map(|u| path_j(u)).collect(), limit);
    let left_out = saved.items.iter().filter(|i| i.flag.as_deref() == Some("left_out")).count();
    let summary = plan_summary(count("rename"), count("unchanged"), left_out, count("conflict"), count("invalid"), saved.ready);
    Ok(Doc::ok(
        o! {
            "summary": summary,
            "plan": o! {
                "id": id,
                "file": path_j(&file),
                "folder": folder,
                "counts": o! { "rename": count("rename"), "unchanged": count("unchanged"), "left_out": left_out, "conflict": count("conflict"), "invalid": count("invalid") },
                "ready": saved.ready,
                "show": show,
                "items": items,
                "items_total": items_total,
                "unreadable": unreadable,
                "unreadable_total": unreadable_total,
                "more": items_total > limit || unreadable_total > limit,
            },
        },
    ))
}

/// The rows a plan's apply leaves out: the paths `--exclude` gave (plan), or the plan's saved
/// exclusions (apply, matched again: `saved_exclusions`).
enum Leave<'a> {
    Given(&'a [&'a OsStr]),
    Saved(&'a [SavedExclusion]),
}

/// A plan as the planner works it out from its inputs NOW: what `plan` saves, and what `apply`
/// requires a saved plan to equal before anything is renamed.
struct Derived {
    label: String,
    items: Vec<SavedItem>,
    /// Per row: whether the scan listed it as a link entry (a link the plan renames as itself).
    links: Vec<bool>,
    folders: Vec<SavedFolder>,
    ready: bool,
    unreadable: Vec<PathBuf>,
    excluded: Vec<SavedExclusion>,
    /// The one folder a list of items is in, when there is one.
    folder: Option<PathBuf>,
}

/// The planner, the one route for `plan` and for `apply`'s working out again: the scan of `source`
/// (dates taken read through the guard where the order or a step asks for them), the view, the
/// rows left out (`leave`), the window's preview with the steps, the app's own folders kept out,
/// every folder something is renamed in reached as `apply` reaches it (with its identity), and each
/// renamed row's file id. `at` is the path a scan error names; `then` what was not done.
fn derive(env: &Env, source: &Source, view: &ViewOpts, compiled: Vec<rules::Compiled>, leave: Leave, at: &Path, then: &str) -> Result<Derived, Doc> {
    let listing = scan::scan(source, view.show_hidden, &|| false).map_err(|e| scan_error(&e, at))?;
    // Dates taken, where the order or a step asks for them, read through the guard before
    // anything asks: never by name, never from a link.
    if view.sort == SortKey::Taken || compiled.iter().any(|c| c.needs_taken()) {
        read_dates(env, &listing);
    }
    let listing = Arc::new(listing);
    let order = scan::view(&listing, view);
    // The window's row ticks: rows left out keep their names, and the clash rule judges the rest
    // with them keeping those names (preview.rs, as for an unticked row).
    let excluded = match leave {
        Leave::Given(given) => exclusions(given, env, &listing, &order)?,
        Leave::Saved(saved) => saved_exclusions(saved, &listing, &order)?,
    };
    let saved_out: Vec<SavedExclusion> = if excluded.is_empty() {
        Vec::new()
    } else {
        let ids = Identities::of(&listing, &order);
        order
            .iter()
            .filter(|e| excluded.contains(e))
            .map(|&e| {
                let en = &listing.entries[e as usize];
                SavedExclusion { dir: listing.folders[en.folder as usize].path.clone(), name: en.name.clone(), id: ids.of.get(&e).copied() }
            })
            .collect()
    };
    let job = Job { seq: 1, listing: listing.clone(), view: view.clone(), excluded: Arc::new(excluded), steps: Arc::new(compiled) };
    let Some(pv) = preview::compute(&job, &order, &|| false) else { return Err(Doc::fail("io", "The preview stopped before it was done.".into())) };
    let l = &*listing;
    // (b) a folder to rename that is one of the app's folders or holds one: the whole plan is
    // refused, those folders in `error.items`. (a) an item found inside the app's folders (a scan
    // with --subfolders and --hidden goes there): listed as invalid with its note, so the plan is
    // not ready, as the window lists an item it will not rename (a name it cannot read) and keeps
    // Rename off; so is a portable copy's own `portable` file. Each folder is asked once.
    let mut inside: HashMap<u32, bool> = HashMap::new();
    let mut own_rows: HashMap<u32, &str> = HashMap::new();
    let mut moving: Vec<J> = Vec::new();
    for r in pv.rows.iter().filter(|r| r.status.renames()) {
        let e = &l.entries[r.entry as usize];
        let folder_in = *inside.entry(e.folder).or_insert_with(|| folder_inside_own(env, &l.folders[e.folder as usize].path));
        let item = l.path(r.entry);
        if e.is_dir && checked(env, &item).is_ok_and(|c| holds_own(env, &c)) {
            moving.push(path_j(&item));
        } else if untouchable(env, folder_in, &item, e.is_dir) {
            own_rows.insert(r.entry, "Inside VibeRename's own folders, which it does not rename");
        } else if own_marker(env, &l.folders[e.folder as usize].path, e) {
            own_rows.insert(r.entry, "The file that keeps this copy of VibeRename portable");
        }
    }
    if !moving.is_empty() {
        return Err(Doc::fail("refused", format!("A folder to rename holds VibeRename's own folders, which renaming would move; {then}.")).also("items", moving));
    }
    // Each folder something is renamed in, reached as `apply` will reach it (`reach`: a folder
    // that leads through a link, off this PC's own disks, ... is refused here already, so a plan
    // apply would refuse is never made), with its identity for the plan.
    let mut folders: Vec<SavedFolder> = Vec::new();
    let mut reached: HashSet<u32> = HashSet::new();
    for r in pv.rows.iter().filter(|r| r.status.renames()) {
        let f = l.entries[r.entry as usize].folder;
        if !reached.insert(f) {
            continue;
        }
        let dir = &l.folders[f as usize].path;
        match reach(env, env.places, dir) {
            Ok(at) => {
                if let Some(id) = at.identity() {
                    folders.push(SavedFolder { dir: dir.clone(), id });
                }
            }
            Err(Unreached::Missing) => return Err(Doc::fail("not_found", format!("A folder of the plan is no longer there, so {then}.")).also("path", path_j(dir))),
            Err(Unreached::Changed) => return Err(Doc::fail("changed", format!("A folder of the plan changed while it was being reached, so {then}.")).also("path", path_j(dir))),
            Err(Unreached::Refused(code, state, os)) => return Err(unreached_doc("A folder of the plan", dir, (code, state, os), then)),
        }
    }

    // File ids of what is to be renamed, one listing per folder (as the journal takes them).
    let mut ids: HashMap<u32, Option<HashMap<String, u128>>> = HashMap::new();
    for r in pv.rows.iter().filter(|r| r.status.renames()) {
        let f = l.entries[r.entry as usize].folder;
        ids.entry(f).or_insert_with(|| fsx::ids(&l.folders[f as usize].path).map(|v| v.into_iter().map(|(n, id)| (fold(&n), id)).collect()));
    }
    // Where every row ends up: a renamed folder moves what is in it.
    let mut rows: Vec<apply::Item> = Vec::with_capacity(pv.rows.len());
    let mut lasts: Vec<String> = Vec::with_capacity(pv.rows.len());
    for r in &pv.rows {
        let e = &l.entries[r.entry as usize];
        rows.push(apply::Item { dir: l.folders[e.folder as usize].path.clone(), from: e.name.clone(), to: r.new.clone(), is_dir: e.is_dir, temp: None, id: None, given_up: false, stamp: None });
        lasts.push(if r.status.renames() { r.new.clone() } else { e.name.clone() });
    }
    let finals = apply::dirs_now(&rows, &lasts);
    let mut items = Vec::with_capacity(pv.rows.len());
    let mut links = Vec::with_capacity(pv.rows.len());
    for ((r, it), fin) in pv.rows.iter().zip(&rows).zip(finals) {
        let e = &l.entries[r.entry as usize];
        links.push(e.is_link);
        let id = if r.status.renames() { ids.get(&e.folder).and_then(|m| m.as_ref()).and_then(|m| m.get(&fold(&e.name)).copied()) } else { None };
        items.push(SavedItem {
            dir: it.dir.clone(),
            final_dir: fin,
            from: e.name.clone(),
            to: r.new.clone(),
            is_dir: e.is_dir,
            status: if own_rows.contains_key(&r.entry) { "invalid".into() } else { status_word(r.status).into() },
            note: if let Some(why) = own_rows.get(&r.entry) {
                (*why).into()
            } else if r.status == Status::Excluded {
                "left out".into()
            } else if r.status == Status::Fallback && e.is_link {
                "A link: not opened for a date taken, as that would open what it leads to, so its modified date was used".into()
            } else {
                r.hint.clone()
            },
            size: e.size,
            modified: e.modified,
            id,
            lossy: e.lossy,
            flag: if own_rows.contains_key(&r.entry) { None } else { row_flag(r.status, e.is_link) },
        });
    }
    Ok(Derived {
        label: controller::source_label(Some(source), l),
        ready: pv.clean() && own_rows.is_empty(),
        items,
        links,
        folders,
        unreadable: l.unreadable.clone(),
        excluded: saved_out,
        folder: match l.folders.as_slice() {
            [one] => Some(one.path.clone()),
            _ => None,
        },
    })
}

/// A saved plan worked out again by the planner from its own saved inputs, the way `plan` made it
/// (nothing in the file is taken as it is written). The steps are data that only select
/// among the planner's own step kinds: one that does not read, or is past the window's limits, or
/// cannot work, is `damaged`. The source paths pass the path rule and the probe as `plan`'s did;
/// the scan, the view, the saved exclusions (matched again by identity) and the preview run as
/// `plan` ran them. Then the file must equal the result: every row (folder, old and new name,
/// status, file id, size and time of a file, flag) and every folder's identity, with `ready`
/// computed here, never read. A row or folder without an identity where the volume keeps them is
/// `damaged`; any other difference is `changed`. Nothing of the file's rows is opened before this.
fn rederive(env: &Env, plan: &PlanFile) -> Result<Derived, Doc> {
    let damaged = |detail: String| Doc::fail("refused", "That plan is damaged or was changed by hand, so nothing was renamed.".into()).also("state", "damaged").also("detail", detail);
    for (n, s) in plan.steps.iter().enumerate() {
        if let rules::Rule::Number { digits, .. } = &s.rule
            && *digits > MAX_DIGITS
        {
            return Err(damaged(format!("step {}: digits past {MAX_DIGITS}", n + 1)));
        }
    }
    let compiled = compile(&plan.steps).map_err(|(m, _)| damaged(m))?;
    // The source as plan took it: one folder (opened), or the list of items itself.
    let paths: Vec<PathBuf> = plan.source.folder.iter().chain(&plan.source.items).cloned().collect();
    let first = paths.first().cloned().ok_or_else(|| damaged("no source".into()))?;
    if plan.source.folder.is_some() && !plan.source.items.is_empty() || plan.source.subfolders && plan.source.folder.is_none() {
        return Err(damaged("source".into()));
    }
    for p in &paths {
        let c = checked(env, p).map_err(|r| path_refused("plan's", p.as_os_str(), r))?;
        let not_folder = match (env.probe)(&c) {
            Probe::Folder => false,
            Probe::Device => return Err(path_refused("plan's", p.as_os_str(), PathRefusal::Device)),
            Probe::Elsewhere => return Err(path_refused("plan's", p.as_os_str(), PathRefusal::LinkElsewhere)),
            Probe::Unknown => return Err(path_refused("plan's", p.as_os_str(), PathRefusal::UnknownFolder)),
            Probe::File | Probe::Missing => true,
        };
        if plan.source.folder.is_some() && not_folder {
            return Err(Doc::fail("changed", "Some items changed since the plan was made, so nothing was renamed. Make a new plan.".into()).also("items", vec![o! { "path": path_j(p), "why": "the folder the plan was made of is not a folder now" }]));
        }
    }
    let source = match &plan.source.folder {
        Some(f) => Source::Folder { path: f.clone(), subfolders: plan.source.subfolders },
        None => Source::Items(plan.source.items.clone()),
    };
    let v = &plan.view;
    let view = ViewOpts { what: v.what, filter: v.filter.clone(), show_hidden: v.hidden, sort: v.sort, asc: !v.descending };
    let mut d = derive(env, &source, &view, compiled, Leave::Saved(&plan.excluded), &first, "nothing was renamed")?;
    let differ = same_as_saved(plan, &d)?;
    if !differ.is_empty() {
        // Why, item by item, in the window's words where it can tell: its check before its Rename
        // and the clash rule, on the saved rows whose folders are the planner's own (a row naming
        // any other folder is never looked at); a folder that is not the plan's is named first.
        let dirs: HashSet<String> = d.items.iter().map(|i| plan::key(&i.dir)).collect();
        let (renames, seen): (Vec<apply::Rename>, Vec<apply::Seen>) = plan
            .items
            .iter()
            .filter(|i| i.status == "rename" && dirs.contains(&plan::key(&i.dir)))
            .map(|i| (apply::Rename { dir: i.dir.clone(), from: i.from.clone(), to: i.to.clone(), is_dir: i.is_dir }, apply::Seen { size: i.size, modified: i.modified, id: i.id }))
            .unzip();
        let mut why: Vec<J> = apply::changed_since(&renames, &seen).into_iter().zip(&renames).filter_map(|(w, r)| w.map(|w| o! { "path": path_j(&r.dir.join(&r.from)), "why": w })).collect();
        why.extend(taken_now(&renames));
        let mut items: Vec<J> = differ.iter().filter(|j| j.get("why").and_then(J::as_str) == Some(NOT_THE_FOLDER)).cloned().collect();
        if why.is_empty() {
            items = differ;
        } else {
            items.extend(why);
        }
        items.truncate(ITEMS_LIMIT);
        return Err(Doc::fail("changed", "Some items changed since the plan was made, so nothing was renamed. Make a new plan.".into()).also("items", items));
    }
    // A file the plan file does not list came since: never renamed, never in the batch; ready is
    // judged on the plan's own rows (something renamed, none in conflict or invalid).
    let listed: HashSet<String> = plan.items.iter().map(|i| plan::key(&i.dir.join(&i.from))).collect();
    let keep: Vec<bool> = d.items.iter().map(|i| listed.contains(&plan::key(&i.dir.join(&i.from)))).collect();
    if keep.contains(&false) {
        let mut k = keep.iter();
        d.items.retain(|_| *k.next().unwrap_or(&false));
        let mut k = keep.iter();
        d.links.retain(|_| *k.next().unwrap_or(&false));
        d.ready = d.items.iter().any(|i| i.status == "rename") && !d.items.iter().any(|i| i.status == "conflict" || i.status == "invalid");
    }
    Ok(d)
}

/// The saved plan's rows and folders against the planner's (`rederive`): ids required where the
/// volume keeps them (`damaged`), then equal row for row, by folder and old name (`changed`, the
/// rows that differ in `error.items`). A folder row's size and time are not compared (they change
/// with what is inside it; only that it is still a folder counts, as the window's check before its
/// Rename has it).
fn same_as_saved(plan: &PlanFile, d: &Derived) -> Result<Vec<J>, Doc> {
    let key = |i: &SavedItem| plan::key(&i.dir.join(&i.from));
    let saved: HashMap<String, &SavedItem> = plan.items.iter().map(|i| (key(i), i)).collect();
    let folders: HashMap<String, (u64, u128)> = plan.folders.iter().map(|f| (plan::key(&f.dir), f.id)).collect();
    let no_id = d.items.iter().any(|i| i.id.is_some() && saved.get(&key(i)).is_some_and(|s| s.id.is_none() && s.status == i.status)) || d.folders.iter().any(|f| !folders.contains_key(&plan::key(&f.dir)));
    if no_id {
        return Err(Doc::fail("refused", "That plan is damaged or was changed by hand (a row or folder lacks the file id VibeRename records on this drive), so nothing was renamed.".into()).also("state", "damaged"));
    }
    // A folder row a Date step on the date taken renamed was saved by 0.2.5 with a file's flag and
    // note for the modified date standing in; a folder now takes its modified date without them.
    // Such a row is read as it is made now, so a plan 0.2.5 made still applies.
    fn flag_note(i: &SavedItem) -> (Option<&str>, &str) {
        let before = matches!(
            (i.flag.as_deref(), i.note.as_str()),
            (Some("no_exif"), "No date taken in this file: its modified date was used")
                | (Some("link"), "A link: not opened for a date taken, as that would open what it leads to, so its modified date was used")
                | (Some("online_only"), "Online-only (kept in the cloud): not opened, since that would download it, so its modified date was used")
        );
        if i.is_dir && i.status == "rename" && before { (None, "") } else { (i.flag.as_deref(), i.note.as_str()) }
    }
    let same = |a: &SavedItem, b: &SavedItem| {
        let file = |i: &SavedItem| if i.is_dir { (0, 0) } else { (i.size, i.modified) };
        a.dir == b.dir && a.final_dir == b.final_dir && a.from == b.from && a.to == b.to && a.is_dir == b.is_dir && a.status == b.status && a.id == b.id && a.lossy == b.lossy && flag_note(a) == flag_note(b) && file(a) == file(b)
    };
    let mut differ: Vec<J> = Vec::new();
    // A folder that is not the one the plan was made in (its identity now), named first.
    for f in d.folders.iter().filter(|f| folders.get(&plan::key(&f.dir)) != Some(&f.id)) {
        differ.push(o! { "path": path_j(&f.dir), "why": NOT_THE_FOLDER });
    }
    // Only the rows the plan renames decide, as the window's check before its Rename looks only at
    // those (owner's ruling, 2026-12-01): a row that keeps its name, gone or changed, and a file
    // the plan file does not list (it came since: `rederive` leaves it out of the batch) never stop
    // the batch. A row renamed on either side must be equal; a name the batch needs taken now makes
    // its row a conflict, so it still differs.
    for i in &d.items {
        match saved.get(&key(i)) {
            Some(s) if same(s, i) => {}
            Some(s) if s.status == "rename" || i.status == "rename" => differ.push(o! { "path": path_j(&i.dir.join(&i.from)), "why": "the plan file does not say what plan works out for it now" }),
            _ => {}
        }
    }
    let derived: HashSet<String> = d.items.iter().map(key).collect();
    for i in plan.items.iter().filter(|i| i.status == "rename" && !derived.contains(&key(i))) {
        differ.push(o! { "path": path_j(&i.dir.join(&i.from)), "why": "plan does not list it now" });
    }
    let derived_folders: HashSet<String> = d.folders.iter().map(|f| plan::key(&f.dir)).collect();
    for f in plan.folders.iter().filter(|f| !derived_folders.contains(&plan::key(&f.dir))) {
        differ.push(o! { "path": path_j(&f.dir), "why": "plan renames nothing in this folder now" });
    }
    Ok(differ)
}

/// The why of a folder that is not the one a plan was made in (`same_as_saved`).
const NOT_THE_FOLDER: &str = "its folder is not the folder the plan was made in";

/// The preview's clash rule (`names::clashes`) on each folder as it is now, with the plan's new
/// names: a new name another file or folder has taken since the plan (one that keeps its name)
/// is found here, before anything is renamed. A folder that cannot be listed is
/// `changed_since`'s to report.
fn taken_now(renames: &[apply::Rename]) -> Vec<J> {
    let mut by_dir: Vec<(String, &Path, HashMap<&str, &str>)> = Vec::new();
    for r in renames {
        let k = plan::key(&r.dir);
        match by_dir.iter_mut().find(|d| d.0 == k) {
            Some(d) => {
                d.2.insert(&r.from, &r.to);
            }
            None => by_dir.push((k, r.dir.as_path(), HashMap::from([(r.from.as_str(), r.to.as_str())]))),
        }
    }
    let mut out = Vec::new();
    for (_, dir, news) in by_dir {
        let Ok(now) = fsx::list(dir) else { continue };
        let slots: Vec<Slot> = now.iter().map(|f| Slot { current: &f.name, new: news.get(f.name.as_str()).copied() }).collect();
        for (k, clash) in names::clashes(&slots).into_iter().enumerate() {
            if let (Some(o), Some(new)) = (clash, slots[k].new) {
                out.push(o! { "path": path_j(&dir.join(slots[k].current)), "why": format!("its new name {new} is taken now by {}", slots[o].current) });
            }
        }
    }
    out
}

/// The plan with this id, from the app's own plans folder only: the id is checked to be one
/// (and not older than PLAN_DAYS, by the time in it) before it is joined to anything, and the
/// file is read through the plans folder held as itself (`OwnFolder::read_capped`: opened as
/// itself by the folder's handle, at most PLAN_CAP bytes). With it, that held folder (for the
/// plan's mark and lock).
fn load_plan(arg: &OsStr, env: &Env) -> Result<(PlanFile, OwnFolder), Doc> {
    let Some(id) = arg.to_str().filter(|s| is_plan_id(s)) else {
        return Err(Doc::from(core::usage(&APP, None, "apply takes the id a plan printed (like 001795410101797-63196), not a path or anything else.", Some(arg))));
    };
    let gone = || Doc::fail("not_found", format!("There is no plan with that id: it was never made, or it is more than {PLAN_DAYS} days old.")).also("value", id);
    if plan_time(id).is_none_or(|ms| ms < plan_cutoff()) {
        return Err(gone());
    }
    let file = plans_dir(env).join(format!("{id}.json"));
    let Some(plans) = plans_folder(env, false)? else { return Err(gone()) };
    let bytes = match plans.read_capped(&format!("{id}.json"), PLAN_CAP) {
        Ok(b) => b,
        Err(ReadRefusal::Missing) => return Err(gone()),
        Err(ReadRefusal::Io(e)) => return Err(Doc::fail("io", "The plan could not be read.".into()).also("path", path_j(&file)).also("detail", core::os_words(&e))),
        Err(r) => return Err(Doc::fail("refused", "The plan file is not a regular file VibeRename can read, so nothing was renamed.".into()).also("state", r.word()).also("path", path_j(&file))),
    };
    match serde_json::from_slice::<PlanFile>(&bytes) {
        Ok(p) if sound_plan(&p) && p.id == id => Ok((p, plans)),
        _ => Err(Doc::fail("refused", "That plan is damaged or was changed by hand, so nothing was renamed.".into()).also("state", "damaged").also("path", path_j(&file))),
    }
}

/// A plan's applied mark, `<id>.applied`: `{"state": "claimed", "batch": <id>}` from before the
/// first rename (the batch id chosen first, `apply::new_batch_id`), `{"state": "done", ...}` once
/// the run ended. Written whole by the plans folder's writer (`OwnFolder::write`: a temporary file
/// made by the held folder's handle, moved onto the name by it), so a mark is there with its
/// content or not at all, and a link planted at its name is replaced,
/// never written through: a fresh one with the move that never replaces (the
/// claim itself), a claimed-again one replacing the old. The rule when a mark is there:
/// - `done` is applied, for good;
/// - `started` (written right before the engine runs) is applied, for good: its batch
///   may have been rolled back since, by `recover` or by the window, which knows no plans;
/// - `claimed` whose batch the journal does not hold never renamed anything (it ended before its
///   run, or its run renamed nothing and the engine left no batch): claimed again, unless that
///   batch is older than the journal's oldest batch (the journal keeps the newest 20, so one
///   pushed out by later renames is applied, never "never started");
/// - `claimed` whose batch the journal holds is applied (its batch id in `error.detail`, for
///   undo), whether that batch finished, was undone, or waits for the window's recovery;
/// - a mark that is empty, garbled or cannot be read counts as applied.
///
/// While an apply runs, it holds `<id>.lock` (the plans folder's lock file, `OwnFolder::lock`:
/// made or opened as itself by the folder's handle, held with no sharing and deleted when the
/// handle closes, however the process ends; a link planted there is refused, its target never
/// deleted): another apply of the plan is `busy`. A claim that ends before
/// anything was renamed removes its mark by the folder's handle (`Claim`'s drop), so the plan
/// stays applicable. The plans folder stays held while the claim lives.
struct Claim {
    _lock: guard::Lock,
    plans: OwnFolder,
    /// The mark's name in the plans folder.
    mark: String,
    batch: String,
    /// The run started: the mark stays (and says `done` once it ended).
    keep: bool,
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.keep {
            let _ = guard::delete_at(self.plans.held(), OsStr::new(&self.mark));
        }
    }
}

/// The plan's `<id>.lock` taken in the held plans folder (`OwnFolder::lock`): while it is held,
/// the plan's mark is this process's to change.
fn plan_lock(plans: &OwnFolder, id: &str) -> Result<guard::Lock, AtError> {
    plans.lock(&format!("{id}.lock"))
}

/// `[{batch, folder, time}]` for these batches: what `error.items` names when a batch blocks.
fn batch_items(batches: &[&apply::Batch]) -> J {
    J::Arr(batches.iter().map(|b| batch_row(&b.id, &b.folder, b.time)).collect())
}

fn batch_row(id: &str, folder: &str, time: u64) -> J {
    o! { "batch": id, "folder": folder, "time": rfc3339(time) }
}

fn claim(plans: OwnFolder, id: &str, j: &Journal) -> Result<Claim, Doc> {
    let busy = || Doc::fail("busy", "Another apply of this plan is running, so nothing was renamed.".into()).also("state", "running");
    let io = |e: &AtError| Doc::fail("io", "The plan could not be marked as applied, so nothing was renamed.".into()).also("detail", at_words(e));
    let applied = |batch: Option<&str>| {
        // A plan whose apply was cut short says so, with its batch for recover (it used to say
        // `done`); any other mark is a plan applied, its batch (when known) in detail for undo.
        if let Some(b) = batch.filter(|b| is_batch_id(b)).and_then(|b| j.load(b)).filter(|b| b.unfinished()) {
            return Doc::fail("refused", "This plan's apply was interrupted (error.items names its batch), so it is not applied again; nothing was renamed.".into()).also("state", "interrupted").also("items", batch_items(&[&b]));
        }
        let d = Doc::fail("refused", "This plan was applied already: a plan is applied once. Make a new plan.".into()).also("state", "done");
        match batch {
            Some(b) => d.also("detail", b),
            None => d,
        }
    };
    let lock = match plan_lock(&plans, id) {
        Ok(l) => l,
        Err(AtError::Busy) => return Err(busy()),
        Err(e @ AtError::Io(_)) => return Err(io(&e)),
        // Something VibeRename did not make at the lock's name (a link, a folder, a file with
        // another name): never followed, never deleted.
        Err(e) => {
            let at = plain_drive_path(plans.path()).join(format!("{id}.lock"));
            return Err(Doc::fail("refused", "Something VibeRename did not make (a link, a folder or a hard link) is where this plan's lock file goes, so nothing was renamed.".into()).also("state", e.word()).also("path", path_j(&at)));
        }
    };
    let mark = format!("{id}.applied");
    // The mark opened as itself by the held folder's handle, capped (a link, a folder or a big
    // file there is not read: an applied plan).
    let fresh = match plans.read_capped(&mark, 4096) {
        Err(ReadRefusal::Missing) => true,
        Err(_) => return Err(applied(None)),
        Ok(bytes) => {
            let v = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
            let field = |k: &str| v.as_ref().and_then(|v| v.get(k)).and_then(|s| s.as_str()).map(String::from);
            // Only a full journal can have pushed a batch out (it keeps the newest KEEP): then one
            // older than its oldest is a batch that ran.
            let pushed_out = |b: &str| {
                let kept = j.history();
                kept.len() >= apply::KEEP && kept.last().is_some_and(|oldest| b < oldest.id.as_str())
            };
            match (field("state").as_deref(), field("batch")) {
                (Some("claimed"), Some(b)) if is_batch_id(&b) && !j.holds(&b) && !pushed_out(&b) => false,
                (_, b) => return Err(applied(b.as_deref())),
            }
        }
    };
    let batch = apply::new_batch_id();
    let body = serde_json::to_vec_pretty(&o! { "state": "claimed", "batch": batch.clone() }).unwrap_or_default();
    match apply::write_held(&plans, &mark, &body, !fresh) {
        Ok(()) => Ok(Claim { _lock: lock, plans, mark, batch, keep: false }),
        // The no-replace move is the claim: losing it means another apply has the mark.
        Err(AtError::Exists) => Err(busy()),
        Err(e) => Err(io(&e)),
    }
}
/// The batches cut short (or being run by another process now) that touch these rows: every
/// path they name before and after (`apply::touches`). A rename over the items of one cut short
/// could leave its recovery unsure; one anywhere else is no reason to wait (an older
/// refusal blocked every apply on every folder until a person opened the window). A finished batch
/// that is claimed right now (the window undoing it: it still says done until its first save) is
/// running too.
///
/// Judged in canonical form: the plan's paths are built from the folders `apply`
/// walked (`engine_dir`), each batch is put in canonical form by the same walk
/// (`canonical_batch`: every folder it names resolved to where the walk reaches, a junction onto a
/// local drive judged by its target), so the same files met through a junction and through their
/// own path are the same paths, and a folder inside another's is inside it. A batch that cannot be
/// put in that form (a folder of it that cannot be walked) is counted as in the way.
///
/// `except`: the batch of this very apply, once it is on disk (the second look).
fn blocking(j: &Journal, rows: &[&SavedItem], engine_dir: &dyn Fn(&Path) -> PathBuf, except: Option<&str>) -> (Vec<apply::Batch>, Vec<apply::Batch>) {
    // The plan's rows on the folders walked, and where each ends up (a renamed folder moves what
    // is in it), as the engine will run them.
    let items: Vec<apply::Item> = rows.iter().map(|i| apply::Item { dir: engine_dir(&i.dir), from: i.from.clone(), to: i.to.clone(), is_dir: i.is_dir, temp: None, id: None, given_up: false, stamp: None }).collect();
    let tos: Vec<String> = rows.iter().map(|i| i.to.clone()).collect();
    let finals = apply::dirs_now(&items, &tos);
    let mut mine: HashSet<String> = HashSet::new();
    for (it, fin) in items.iter().zip(&finals) {
        mine.insert(plan::key(&it.dir.join(&it.from)));
        mine.insert(plan::key(&it.dir.join(&it.to)));
        mine.insert(plan::key(&fin.join(&it.to)));
    }
    let open: Vec<apply::Batch> = j
        .all()
        .into_iter()
        .filter(|b| Some(b.id.as_str()) != except && (b.unfinished() || j.claimed(&b.id)) && j.canonical(b).is_none_or(|c| apply::touches(&c, &mine)))
        .collect();
    open.into_iter().partition(|b| !j.live(&b.id))
}

/// A folder of a batch in canonical form, for judging overlaps only (nothing is
/// opened but the walk's steps): on a drive, the path the walk reaches (`PERSON_WALK`: a junction
/// onto a local drive judged by its target); a folder that is not there (renamed or moved by its
/// batch, or since) is its nearest folder above that is there, with the rest of the text below it;
/// a share, or a drive that leads to another machine, as its own text (no network contact to
/// judge an overlap: such a folder is never the same as one on this PC's disks). None: a folder
/// the walk refuses (a link on the way, a placeholder, an odd name, an error): not known.
fn canonical_dir(dir: &Path) -> Option<PathBuf> {
    CANON_WALKS.with(|n| n.set(n.get() + 1));
    if !matches!(guard::classify(dir), Ok(guard::Form::Drive)) {
        return Some(dir.to_path_buf());
    }
    let mut up = dir.to_path_buf();
    let mut below: Vec<std::ffi::OsString> = Vec::new();
    loop {
        let c = guard::check_path(&up, &cwd(), &guard::NoPlaces).ok()?;
        match guard::walk(&c, PERSON_WALK) {
            Ok(w) if w.is_folder() => {
                let mut p = plain_drive_path(w.as_path());
                p.extend(below.iter().rev());
                return Some(p);
            }
            Err(WalkRefusal::Network) => return Some(dir.to_path_buf()),
            Ok(_) | Err(WalkRefusal::Missing { .. } | WalkRefusal::NotAFolder) => {
                let name = up.file_name()?.to_os_string();
                below.push(name);
                up = up.parent()?.to_path_buf();
            }
            Err(_) => return None,
        }
    }
}

/// A batch in canonical form for judging overlaps (`Journal::with_canon`): each item's folder as
/// `canonical_dir` gives it (the batch's own text where it recorded none other: an old or a
/// window-written batch is resolved by the walk now); None when a folder of it cannot be told,
/// which counts as overlapping everything.
fn canonical_batch(b: &apply::Batch, cache: &mut apply::CanonCache) -> Option<apply::Batch> {
    let mut c = b.clone();
    for it in &mut c.items {
        it.dir = cached_dir(&it.dir, cache)?;
    }
    Some(c)
}

thread_local! {
    /// Folders walked by `canonical_dir` on this thread (a test counts what a judgement costs).
    static CANON_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many folders `canonical_dir` walked on this thread so far (tests: the cost of a judgement).
#[doc(hidden)]
pub fn canonical_walks() -> usize {
    CANON_WALKS.with(|n| n.get())
}

/// `canonical_dir` of `dir` through the judgement's cache.
fn cached_dir(dir: &Path, cache: &mut apply::CanonCache) -> Option<PathBuf> {
    cache.entry(plan::key(dir)).or_insert_with(|| canonical_dir(dir)).clone()
}

/// The window's batches in canonical form for overlaps (`Journal::with_canon` in the
/// controller), so two batches over the same files through a junction's spelling and the folder's
/// own block each other's Undo in the window too. As History was 8 times slower, only each
/// batch's ROOTS are walked (once per judgement, through its cache); an item's folder is its root's
/// canonical form with the rest of its text, which holds for the window's own batches (its scan
/// lists a link inside a folder as an item and never goes through one); an item under no root is
/// walked itself. Where a folder cannot be told (a link the walk refuses, an odd name such as a
/// trailing dot, which the window can make), the batch's own text, as the window always judged it:
/// one it cannot tell must not block every other Undo.
pub fn window_canonical_batch(b: &apply::Batch, cache: &mut apply::CanonCache) -> Option<apply::Batch> {
    let mut c = b.clone();
    for it in &mut c.items {
        let root = b.roots.iter().filter_map(|r| it.dir.strip_prefix(&r.dir).ok().map(|rest| (r, rest))).max_by_key(|(r, _)| r.dir.as_os_str().len());
        let new = match root {
            Some((r, rest)) => cached_dir(&r.dir, cache).map(|d| if rest.as_os_str().is_empty() { d } else { d.join(rest) }),
            None => cached_dir(&it.dir, cache),
        };
        if let Some(d) = new {
            it.dir = d;
        }
    }
    Some(c)
}

fn apply_cmd(p: &core::Parsed, env: &mut Env) -> Result<Doc, Doc> {
    let limit = limit(p, ITEMS_LIMIT);
    apply_plan(&p.args[0], limit, env, &mut Hooks { begin: &mut |_, _| {}, progress: &mut |_, _| {}, stop: &|| false })
}

/// What a detached apply (`start apply`) hears from the run: the batch it runs under and how many
/// renames it plans, right before the first; each item done (done, total); and whether a stop was
/// asked before it began renaming. Plain `apply` hears nothing.
struct Hooks<'h> {
    begin: &'h mut dyn FnMut(&str, usize),
    progress: &'h mut dyn FnMut(usize, usize),
    stop: &'h dyn Fn() -> bool,
}

/// `apply <plan id>`: the plan carried out once, every check first (shared by plain `apply` and
/// the detached copy of `start apply`).
fn apply_plan(plan_arg: &OsStr, limit: usize, env: &mut Env, hooks: &mut Hooks) -> Result<Doc, Doc> {
    let (plan, plans) = load_plan(plan_arg, env)?;
    // The plan's source paths (the caller's, at plan time) through the path rule again before
    // anything opens them: a share whose server is no longer one the person uses is not reached.
    for p in plan.source.folder.iter().chain(&plan.source.items) {
        if let Err(r) = checked(env, p) {
            return Err(path_refused("plan's", p.as_os_str(), r));
        }
    }
    // Applied once (the mark), before anything else is looked at: a plan applied already says so,
    // whatever its folders look like now. A refusal from here on drops the claim and its mark, so
    // the plan stays unused.
    let j = journal(env, true)?;
    let mut claimed = claim(plans, &plan.id, &j)?;
    // The plan worked out again by the planner from its saved inputs: the file's rows
    // are used only once they equal what `plan` works out now, and `ready` is computed here.
    let derived = rederive(env, &plan)?;
    if !derived.ready {
        return Err(Doc::fail("refused", "This plan is not ready (it has conflicts or invalid names, or nothing to rename), so nothing was renamed. Make a new plan once that is fixed.".into()).also("state", "not_ready"));
    }
    let picked: Vec<(&SavedItem, bool)> = derived.items.iter().zip(&derived.links).filter(|(i, _)| i.status == "rename").map(|(i, l)| (i, *l)).collect();
    let rows: Vec<&SavedItem> = picked.iter().map(|(i, _)| *i).collect();
    // Each planned folder reached right before anything opens it: walked from the
    // drive down, as the plan made it, and the engine handed the path walked. Before the check of
    // other batches, which judges by the folders walked. From here the folders are
    // held (`hold`): none of them, nor any folder above one, can be renamed or swapped for a link
    // until the run ends.
    let (at, reaches) = reach_planned(env, &plan, &derived.folders, &rows)?;
    let engine_dir = |d: &Path| at.get(&plan::key(d)).cloned().unwrap_or_else(|| d.to_path_buf());
    // The plan's folders to rename: held with DELETE access, renamed by that very handle.
    let renamed: HashSet<String> = rows.iter().filter(|i| i.is_dir).map(|i| plan::key(&engine_dir(&i.dir).join(&i.from))).collect();
    let held = hold(reaches, &renamed, "nothing was renamed")?;
    let (cut, running) = blocking(&j, &rows, &engine_dir, None);
    if !cut.is_empty() {
        let cut: Vec<&apply::Batch> = cut.iter().collect();
        return Err(Doc::fail("refused", "An interrupted rename touches items of this plan (error.items names it), so nothing was renamed.".into()).also("state", "interrupted").also("items", batch_items(&cut)));
    }
    if !running.is_empty() {
        let running: Vec<&apply::Batch> = running.iter().collect();
        return Err(Doc::fail("busy", "Another VibeRename is renaming items of this plan right now, so nothing was renamed.".into()).also("state", "running").also("items", batch_items(&running)));
    }
    let (renames, seen): (Vec<apply::Rename>, Vec<apply::Seen>) = rows
        .iter()
        .map(|i| (apply::Rename { dir: engine_dir(&i.dir), from: i.from.clone(), to: i.to.clone(), is_dir: i.is_dir }, apply::Seen { size: i.size, modified: i.modified, id: i.id }))
        .unzip();

    // The window's check right before its Rename, here for the whole plan: one item that is not
    // what the plan saw (and the plan's file id now) and nothing is renamed.
    let mut changed: Vec<J> = apply::changed_since(&renames, &seen)
        .into_iter()
        .zip(&renames)
        .filter_map(|(why, r)| why.map(|why| o! { "path": path_j(&r.dir.join(&r.from)), "why": why }))
        .collect();
    changed.extend(taken_now(&renames));
    if !changed.is_empty() {
        let msg = "Some items changed since the plan was made, so nothing was renamed. Make a new plan.".to_string();
        return Err(Doc::fail("changed", msg).also("items", changed));
    }
    // The app's own folders again, right before renaming, by what the file system says now, by
    // the same rule as `plan` (`untouchable`): a path given that is inside them, an item inside
    // them, a folder to rename that is or holds one. A plan made ready meets it unless the disk
    // changed since (a folder swapped for a junction into the app's data, say).
    let mut inside: HashMap<String, bool> = HashMap::new();
    let given = plan.source.folder.iter().chain(&plan.source.items).find(|p| checked(env, p).map_or(true, |c| inside_own(env, &c))).cloned();
    let own = given.or_else(|| {
        rows.iter()
            .find(|i| {
                let folder_in = *inside.entry(plan::key(&i.dir)).or_insert_with(|| folder_inside_own(env, &i.dir));
                untouchable(env, folder_in, &i.dir.join(&i.from), i.is_dir)
            })
            .map(|i| i.dir.join(&i.from))
    });
    if let Some(own) = own {
        return Err(Doc::fail("refused", "That is inside VibeRename's own folders, or a folder to rename holds them, which it does not rename; nothing was renamed.".into()).also("state", "own_folder").also("path", path_j(&own)));
    }
    // A detached run asked to stop during the checks: nothing renamed, the plan still applicable.
    if (hooks.stop)() {
        return Err(Doc::fail("stopped", "The run was asked to stop before it renamed anything, so nothing was renamed.".into()).also("state", "stopped"));
    }
    // From here the run may rename. The mark says `started` with its batch, on the disk before
    // the engine runs: a `started` mark is never claimed again, so a plan whose
    // batch was rolled back later (here by `recover`, or by the window, which knows no plans)
    // stays applied. The price: a kill between this write and the batch's first save leaves the
    // plan used up with nothing renamed. It stays whatever happens (a kill, a panic), and goes
    // only when the engine says nothing was renamed.
    let started = serde_json::to_vec_pretty(&o! { "state": "started", "batch": claimed.batch.clone() }).unwrap_or_default();
    let unmarked = || Doc::fail("io", "The plan could not be marked as applied, so nothing was renamed.".into());
    if let Err(e) = apply::write_held(&claimed.plans, &claimed.mark, &started, true) {
        return Err(unmarked().also("detail", at_words(&e)));
    }
    claimed.keep = true;
    (hooks.begin)(&claimed.batch, renames.len());
    // The folders as the person typed them, where the walk reached them by another path (a junction
    // on the way): recorded beside the walked ones, for the window's text check.
    let typed: HashMap<String, PathBuf> = rows.iter().map(|i| (plan::key(&engine_dir(&i.dir)), i.dir.clone())).collect();
    // What each batch item must be (the engine's items are the renames that change a name, in
    // order): the plan's file id, or its size and time where the volume keeps no ids.
    let expect: Vec<Expect> = picked
        .iter()
        .filter(|(i, _)| i.from != i.to)
        .map(|(i, link)| Expect { id: i.id, stamp: (i.id.is_none() && !i.is_dir).then_some(apply::Stamp { size: i.size, modified: i.modified, created: 0 }), is_dir: i.is_dir, link_ok: *link })
        .collect();
    // Announce, then look: once this batch is on disk as running under its claim, and before
    // its first rename, the other unfinished or claimed batches over the same folders are looked
    // at. One with an EARLIER id (running or interrupted) ends this one with nothing renamed
    // (`busy`, naming it). A running one with a LATER id yields to this one when it looks
    // (by this same rule), so this one waits for it to go (at most GATE_WAIT): gone, this one goes;
    // still there (it looked before this batch was on disk, so it renames), this one yields. Of two
    // applies that start together exactly one goes, the earlier, unless the later was already past
    // its own look; never both.
    let others: std::cell::RefCell<Vec<apply::Batch>> = std::cell::RefCell::new(Vec::new());
    let own_batch = claimed.batch.clone();
    // The batch's file ids are the plan's (the ones the mover proves), never read by path.
    let ids: Vec<Option<u128>> = rows.iter().map(|i| i.id).collect();
    // Without an id, a file's size and time as the plan saw them and the mover proves them right
    // before its rename (a rename changes neither): the journal's stamp, so an Undo never takes
    // another file at its name for it. A folder's creation time the engine reads.
    let stamps: Vec<Option<apply::Stamp>> = rows.iter().map(|i| (i.id.is_none() && !i.is_dir).then_some(apply::Stamp { size: i.size, modified: i.modified, created: 0 })).collect();
    let report = {
        let mut mover = HandleMover::new(&mut *env.hook, held, expect);
        mover.gate = Some(Box::new(|| {
            let until = Instant::now() + GATE_WAIT;
            loop {
                let (cut, running) = blocking(&j, &rows, &engine_dir, Some(&own_batch));
                if cut.is_empty() && running.is_empty() {
                    return Ok(());
                }
                // A later batch caught as it removes itself can read as interrupted for an instant
                // (its claim closed after its file was read): later ones are waited out either way.
                let earlier = cut.iter().chain(&running).any(|b| b.id.as_str() < own_batch.as_str());
                if earlier || Instant::now() >= until {
                    *others.borrow_mut() = cut.into_iter().chain(running).collect();
                    return Err("another VibeRename began renaming these items at the same moment".into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }));
        apply::rename_typed(&j, &claimed.batch, &derived.label, &renames, Some(&ids), Some(&stamps), &|d| typed.get(&plan::key(d)).cloned(), &mut mover, hooks.progress)
    };
    let report = match report {
        Ok(r) => r,
        // Nothing was renamed (the engine's words say why: the journal could not be written, the
        // plan's names clash, or another batch over these items is on disk now), and the engine
        // leaves no batch in the journal for it: the mark goes with `claimed` (its drop), so the
        // plan can be applied again.
        Err(e) => {
            claimed.keep = false;
            let others = others.into_inner();
            if !others.is_empty() {
                let refs: Vec<&apply::Batch> = others.iter().collect();
                return Err(Doc::fail("busy", "Another VibeRename began renaming items of this plan at the same moment (error.items names it), so nothing was renamed.".into()).also("state", "running").also("items", batch_items(&refs)));
            }
            return Err(Doc::fail("io", "Nothing was renamed; detail says why.".into()).also("detail", e));
        }
    };
    // Nothing moved at all (every item failed): the engine removed the batch, as for a run that
    // never started, so the plan stays applicable (its mark goes with `claimed`).
    if report.moved.is_empty() {
        claimed.keep = false;
        drop(claimed);
        let (result, _, _) = apply_report(&plan, &rows, &report, limit, &engine_dir);
        return Ok(Doc::fail("io", "No item could be renamed (result says why for each), so nothing was renamed and the plan can be applied again.".into()).with(result));
    }
    let undo = report.undo_batch();
    // The run happened: the mark stays, and says `done`. One that cannot be updated stays
    // `claimed` with its batch, which the journal holds when anything moved: applied, still.
    let done = o! { "state": "done", "batch": claimed.batch.clone(), "plan": plan.id.clone(), "applied": rfc3339((now_ms() / 1000) as u64), "undo": undo.clone() };
    let _ = apply::write_held(&claimed.plans, &claimed.mark, &serde_json::to_vec_pretty(&done).unwrap_or_default(), true);
    let batch = claimed.batch.clone();
    drop(claimed);
    let (result, renamed, failed) = apply_report(&plan, &rows, &report, limit, &engine_dir);
    if let Some(e) = report.unfinished {
        // Renamed, but the batch is not closed in the journal: it waits as interrupted, and
        // `recover` (or the window's next start) settles it.
        let items = J::Arr(vec![batch_row(&batch, &plan.label, (now_ms() / 1000) as u64)]);
        return Ok(Doc::fail("partial", "The items in result were renamed, but VibeRename's journal could not be finished, so the rename waits as interrupted (error.items names it).".into()).also("state", "interrupted").also("items", items).also("detail", e).with(result));
    }
    if failed == 0 {
        return Ok(Doc::ok(result));
    }
    if renamed == 0 {
        // Something moved (an item left in a temporary name, say) but none got its new name: the
        // batch stays for undo, and the plan is applied.
        return Ok(Doc::fail("io", "No item could be renamed (result says why for each), and this plan is used up: make a new plan.".into()).with(result));
    }
    Ok(Doc::fail("partial", "Some items were renamed and some could not be (result says which); undo with result's batch id takes back the renamed ones.".into()).with(result))
}

/// apply's report: each planned row renamed or failed, from the run's own report (`moved`, and
/// `failed` in item order), never read back from the journal. A plain value built here alone,
/// so a detached run can write the same into its run file. Failed rows come first, so a cap
/// (`--limit`) never hides one behind the renamed ones. Also the counts (renamed, failed).
///
/// `engine_dir` is the folder the engine was handed for a planned one (the path walked, which may
/// spell it with the names as the volume stores them): the run's report names items by it.
fn apply_report(plan: &PlanFile, rows: &[&SavedItem], report: &apply::Report, limit: usize, engine_dir: &dyn Fn(&Path) -> PathBuf) -> (J, usize, usize) {
    let moved: HashMap<String, &PathBuf> = report.moved.iter().map(|(a, b)| (plan::key(a), b)).collect();
    let mut why = report.failed.iter().map(|f| f.1.clone());
    let (mut ok_rows, mut failed_rows) = (Vec::new(), Vec::new());
    for i in rows {
        let ok = moved.get(&plan::key(&engine_dir(&i.dir).join(&i.from))).is_some_and(|to| to.file_name().is_some_and(|n| *n == *i.to));
        let note = if ok { None } else { Some(why.next().unwrap_or_else(|| "not renamed".into())) };
        let row = o! {
            "from": path_j(&i.dir.join(&i.from)),
            "to": path_j(&i.final_dir.join(&i.to)),
            "result": if ok { "renamed" } else { "failed" },
            "reason": note.as_deref().map(item_reason),
            "note": note,
        };
        if ok { ok_rows.push(row) } else { failed_rows.push(row) }
    }
    let (renamed, failed) = (ok_rows.len(), failed_rows.len());
    failed_rows.extend(ok_rows);
    let (items, items_total) = capped(failed_rows, limit);
    let summary = if failed == 0 { format!("Renamed {renamed} items.") } else { format!("Renamed {renamed} of {} items; {failed} could not be renamed.", renamed + failed) };
    let undo = report.undo_batch();
    let result = o! {
        "summary": summary,
        "applied": o! { "plan": plan.id.clone(), "undo": undo, "counts": o! { "renamed": renamed, "failed": failed }, "items": items, "items_total": items_total, "more": items_total > limit },
    };
    (result, renamed, failed)
}

/// The folder the engine's sentence names (one of the batch's), for `error.path`.
fn named_path(msg: &str, candidates: &[PathBuf]) -> Option<String> {
    let mut c: Vec<String> = candidates.iter().map(|p| p.display().to_string()).filter(|p| !p.is_empty()).collect();
    c.sort_by_key(|p| std::cmp::Reverse(p.len()));
    c.into_iter().find(|p| msg.contains(p.as_str()))
}

fn undo_cmd(p: &core::Parsed, env: &mut Env) -> Result<Doc, Doc> {
    // Always the batch named: never "the latest", which may be one the person made in the window.
    let a = &p.args[0];
    let Some(id) = a.to_str().filter(|s| is_batch_id(s)).map(String::from) else {
        return Err(Doc::from(core::usage(&APP, None, &format!("That is not a batch id ({EXE} history lists them; apply prints the one it made)."), Some(a))));
    };
    let limit = limit(p, ITEMS_LIMIT);
    let j = journal(env, false)?;
    // A batch file that is there but does not read as one this app wrote is damaged (it said
    // not_found), as `recover` says.
    let Some(b) = j.load(&id) else {
        if j.holds(&id) {
            return Err(Doc::fail("refused", "That batch's journal file is damaged, so nothing was undone.".into()).also("state", "damaged").also("value", id));
        }
        return Err(Doc::fail("not_found", "There is no batch with that id in the history (the newest 20 are kept).".into()).also("value", id.clone()).also("state", "not_found").also("detail", "This batch is no longer in the history"));
    };
    // Every folder of the batch reached before the engine opens any, the batch's ids
    // required where the volume keeps them, and its folders held for the run.
    let mut mover = batch_mover(env, &j, &b, "nothing was undone").map_err(|d| d.also("value", id.clone()))?;
    let r = match apply::undo_with(&j, &id, true, &mut mover, &mut |_, _| {}) {
        Ok(r) => r,
        Err(e) if e.starts_with(apply::CLAIM_BLOCKED) => return Err(claim_blocked(&j, &id).also("value", id.clone()).also("detail", e)),
        Err(e) if e.starts_with(apply::CLAIM_LINKED) => return Err(claim_linked(&j, &id).also("value", id.clone()).also("detail", e)),
        Err(e) => {
            let state = undo_state(&e);
            let (code, msg) = match state {
                "not_found" => ("not_found", "There is no batch with that id in the history (the newest 20 are kept)."),
                "running" => ("busy", "Another VibeRename is renaming, undoing or recovering these items right now, so nothing was undone."),
                "journal" => ("io", "VibeRename's journal could not be written, so nothing was undone; detail says why."),
                _ => ("refused", "This batch cannot be undone now, so nothing was undone; error.state says why."),
            };
            let near: Vec<PathBuf> = j.load(&id).map(|b| b.roots.iter().map(|r| r.dir.clone()).chain(apply::dirs_now(&b.items, &b.at)).chain(b.items.iter().map(|i| i.dir.clone())).collect()).unwrap_or_default();
            let d = Doc::fail(code, msg.into()).also("value", id.clone()).also("state", state);
            let d = match j.load(&id).filter(|b| b.unfinished() && state == "interrupted") {
                Some(b) => d.also("items", batch_items(&[&b])),
                None => d,
            };
            let d = match named_path(&e, &near) {
                Some(p) => d.also("path", p),
                None => d,
            };
            return Err(d.also("detail", e));
        }
    };
    let (items, items_total) = capped(r.moved.iter().map(|(a, b)| o! { "from": path_j(a), "to": path_j(b) }).collect(), limit);
    let (left_alone, left_alone_total) = capped(reasons(&r.skipped), limit);
    let (failed, failed_total) = capped(reasons(&r.failed), limit);
    let summary = if r.failed.is_empty() && r.skipped.is_empty() {
        format!("Undid {} items.", r.ok)
    } else {
        format!("Undid {} items; {} were left as they are and {} could not be undone ({} still to undo later).", r.ok, r.skipped.len(), r.failed.len(), r.still)
    };
    let result = o! {
        "summary": summary,
        "undo": o! {
            "id": id.clone(),
            "undone": r.ok,
            "items": items,
            "items_total": items_total,
            "left_alone": left_alone,
            "left_alone_total": left_alone_total,
            "failed": failed,
            "failed_total": failed_total,
            "still_to_undo": r.still,
            "more": items_total > limit || left_alone_total > limit || failed_total > limit,
        },
    };
    if let Some(e) = r.unfinished {
        return Ok(Doc::fail("partial", "Undo changed names, but the journal could not be finished. Run recover with this batch id and --old-names to finish the undo.".into()).also("state", "interrupted").also("items", batch_items(&[&b])).also("detail", e).with(result));
    }
    if r.failed.is_empty() && r.skipped.is_empty() {
        return Ok(Doc::ok(result));
    }
    // Some undone and some not is `partial`; nothing undone is `changed` (all changed since)
    // or `io` (failed).
    if r.ok > 0 {
        return Ok(Doc::fail("partial", "Some items were undone and some were not (see left_alone and failed).".into()).with(result));
    }
    let code = if r.failed.is_empty() { "changed" } else { "io" };
    Ok(Doc::fail(code, "No item was undone (see left_alone and failed).".into()).with(result))
}

/// The engine's words for why a batch cannot be undone now (apply.rs `blocked`, `undo`) as a
/// state code (codes, never the window's advice); the words stay in `detail`.
fn undo_state(e: &str) -> &'static str {
    if e.starts_with("This batch is no longer") {
        "not_found"
    } else if e.starts_with("Another VibeRename") {
        "running"
    } else if e == "This batch did not finish" {
        "interrupted"
    } else if e.starts_with("An interrupted rename") {
        "interrupted_newer"
    } else if e.starts_with("A newer rename") {
        "newer_batch"
    } else if e == "Already undone" {
        "undone"
    } else if e.starts_with("Nothing of it is left") {
        "nothing_left"
    } else if e.starts_with("Undone except") || e.starts_with("VibeRename gave up") {
        "given_up"
    } else if e.contains("could not be reached") {
        "away"
    } else if e.contains("is now a different") {
        "other_volume"
    } else if e.contains("is not the folder this batch renamed in") {
        "folder_changed"
    } else if e.contains("journal could not be") {
        "journal"
    } else {
        "blocked"
    }
}

/// Why an item was left as it is or failed, in the engine's words (undo, recovery), as a code.
fn item_reason(why: &str) -> &'static str {
    if why.contains("could not be reached") {
        "away"
    } else if why.contains("is a different drive now") || why.contains("is a different share now") {
        "other_volume"
    } else if why.contains("is not the folder this rename was made in") {
        "folder_changed"
    } else if why.starts_with("renamed since") || why.starts_with("renamed or moved since") || why.starts_with("renamed, moved or deleted since") {
        "renamed_since"
    } else if why.starts_with("another file has this name now") {
        "replaced"
    } else if why.starts_with("it is not the item this rename was planned for") {
        // The companion's mover found another file id, size or time, or a link, at the name.
        "changed"
    } else if why.starts_with("left as it is, as the folder") {
        "folder_left"
    } else if why.contains("keeps no file ids") || why.contains("cannot tell which file") {
        "ambiguous"
    } else if why.starts_with("not found under any") {
        "not_found"
    } else if why.starts_with("it could not be checked") {
        "unknown"
    } else if why.contains("could not get its old name back") {
        // apply.rs `go_home`: left in a temporary name (undo takes it home).
        "stranded"
    } else if why.starts_with("put back:") {
        "put_back"
    } else if why.contains("is taken by another file or folder") || why.contains("is still taken by an item") {
        "taken"
    } else if why.starts_with("it is open in another program") {
        "in_use"
    } else if why.starts_with("access denied") {
        "denied"
    } else if why.starts_with("it is no longer there") {
        "gone"
    } else if why.starts_with("the disk is write-protected") {
        "write_protected"
    } else if why.starts_with("Windows refused the new name") {
        "name_refused"
    } else if why.starts_with("the name or path is too long") {
        "too_long"
    } else if why.starts_with("the journal could not be written") {
        "journal"
    } else {
        "failed"
    }
}

/// `[{path, reason, detail}]`: each item's reason as a code, the engine's words beside it without
/// the window's "check it in Explorer".
fn reasons(v: &[(String, String)]) -> Vec<J> {
    v.iter().map(|(p, why)| o! { "path": p.clone(), "reason": item_reason(why), "detail": why.replace("; check it in Explorer", "") }).collect()
}

/// A batch's state as the journal has it, in words: `interrupted` (cut short), `running` (another
/// process runs it now), `done`, `partly_undone`, `undone`.
fn batch_state(j: &Journal, b: &apply::Batch) -> &'static str {
    match b.state {
        apply::State::Running | apply::State::Undoing if j.live(&b.id) => "running",
        apply::State::Running | apply::State::Undoing => "interrupted",
        apply::State::Undone => "undone",
        apply::State::Done if b.partly => "partly_undone",
        apply::State::Done => "done",
    }
}

/// The refusal when a link is where a batch's claim file goes (`apply::CLAIM_LINKED`, a held
/// journal folder): `link`, the path in `error.path`.
fn claim_linked(j: &Journal, id: &str) -> Doc {
    Doc::fail("refused", "A link is where this batch's claim file goes; VibeRename never follows one, so nothing was changed.".into()).also("state", "link").also("path", path_j(&j.run_path(id)))
}

/// The refusal when something VibeRename did not make (a folder, a read-only file it cannot make
/// writable) is where a batch's claim file goes (`apply::CLAIM_BLOCKED`): the file in `error.path`.
fn claim_blocked(j: &Journal, id: &str) -> Doc {
    Doc::fail("refused", "Something VibeRename did not make (a folder or a read-only file) is where this batch's claim file goes, so nothing was changed.".into()).also("state", "claim_blocked").also("path", path_j(&j.run_path(id)))
}

fn recover_cmd(p: &core::Parsed, env: &mut Env) -> Result<Doc, Doc> {
    let a = &p.args[0];
    let Some(id) = a.to_str().filter(|s| is_batch_id(s)).map(String::from) else {
        return Err(Doc::from(core::usage(&APP, None, &format!("That is not a batch id ({EXE} history lists the interrupted ones)."), Some(a))));
    };
    // Exactly one of the three: core's `one_of`.
    let give_up = p.flag("--give-up");
    let end = if p.flag("--old-names") { apply::End::OldNames } else { apply::End::NewNames };
    let limit = limit(p, ITEMS_LIMIT);
    let j = journal(env, false)?;
    // What the batch says is waiting at this first look: what --give-up gives up on, as the
    // window's question passes on what it showed, never more.
    // A first look, read only, for the plain refusals; the engine looks again under its claim.
    let (mut mover, asked, undoing_now) = match j.load(&id) {
        None if j.holds(&id) => return Err(Doc::fail("refused", "That batch's journal file is damaged, so nothing was changed.".into()).also("state", "damaged").also("value", id)),
        None => return Err(Doc::fail("not_found", "There is no batch with that id in the journal.".into()).also("value", id)),
        Some(b) if !b.unfinished() => return Err(Doc::fail("refused", "That batch was not interrupted, so there is nothing to recover; nothing was changed.".into()).also("state", batch_state(&j, &b)).also("value", id)),
        // Whether another process runs it is the engine's claim to say (an exclusive open, the
        // real lock), never a listing's guess.
        // Every folder of the batch reached before the engine opens any, the batch's
        // ids required where the volume keeps them, and its folders held for the run.
        Some(b) => (batch_mover(env, &j, &b, "nothing was changed").map_err(|d| d.also("value", id.clone()))?, b.waiting.clone(), b.state == apply::State::Undoing),
    };
    let recovered = if give_up {
        // The window's Give up (`controller::recover_with`): the engine's own, by handle here.
        apply::give_up(&j, &id, asked.as_ref(), &mut mover, &mut |_, _| {}).map(|r| (r, undoing_now))
    } else {
        apply::recover_to(&j, &id, end, &mut mover, &mut |_, _| {})
    };
    let (r, undoing) = match recovered {
        Ok((r, _)) if r.ask_again.is_some() => {
            // More out of reach than the batch said: nothing done, the batch says the new number.
            return Err(Doc::fail("changed", "More of the batch's items are out of reach now than it said were waiting, so nothing was given up on; the batch now says how many are waiting (history <id>).".into())
                .also("state", "waiting_grew")
                .also("value", id)
                .with(o! { "summary": format!("Nothing was given up on: {} items are out of reach now.", r.still), "waiting": r.still }));
        }
        Ok(x) => x,
        Err(e) => {
            let d = if e.starts_with(apply::CLAIM_BLOCKED) {
                claim_blocked(&j, &id)
            } else if e.starts_with(apply::CLAIM_LINKED) {
                claim_linked(&j, &id)
            } else if e.starts_with("Another VibeRename") {
                Doc::fail("busy", "Another VibeRename is running this batch right now, so nothing was changed.".into()).also("state", "running")
            } else if e.starts_with("The interrupted batch is no longer") {
                Doc::fail("not_found", "There is no batch with that id in the journal.".into())
            } else if e == "This batch is not unfinished" {
                let state = j.load(&id).map_or("closed", |b| batch_state(&j, &b));
                Doc::fail("refused", "That batch was not interrupted, so there is nothing to recover; nothing was changed.".into()).also("state", state)
            } else if e.starts_with("Done, but") {
                Doc::fail("io", "The items were renamed, but VibeRename's journal could not be finished, so the batch may still be listed as interrupted.".into()).also("state", "journal")
            } else {
                Doc::fail("io", "VibeRename's journal could not be written, so nothing was changed.".into()).also("state", "journal")
            };
            return Err(d.also("value", id).also("detail", e));
        }
    };
    let state = match j.load(&id) {
        Some(b) => batch_state(&j, &b),
        None if j.holds(&id) => "damaged",
        // Rolled back completely, nothing left to undo: the engine closed it.
        None => "closed",
    };
    let (items, items_total) = capped(r.moved.iter().map(|(a, b)| o! { "from": path_j(a), "to": path_j(b) }).collect(), limit);
    let (left, left_total) = capped(reasons(&r.failed), limit);
    let kind = if undoing { "undo" } else { "rename" };
    // Give up finishes: a rename ends with its new names, an undo with its old ones.
    let old = if give_up { undoing } else { end == apply::End::OldNames };
    let ended = if old { "old_names" } else { "new_names" };
    // Items given up on are left as they are by request (listed in left, reason away): only more
    // left than that, or a batch still open, is partial.
    let whole = !r.again && r.failed.len() <= if give_up { r.given_up } else { 0 };
    let summary = if give_up && whole {
        format!("The interrupted {kind} was finished and closed, giving up on {} items out of reach: {} items moved, {} settled.", r.given_up, r.moved.len(), r.ok)
    } else if whole {
        format!("The interrupted {kind} now has its {}: {} items moved, {} settled.", ended.replace('_', " "), r.moved.len(), r.ok)
    } else {
        let stays = if r.again { " It stays interrupted until the rest can be reached." } else { "" };
        format!("The interrupted {kind} was recovered in part: {} items moved, {} settled, {} left as they are.{stays}", r.moved.len(), r.ok, r.failed.len())
    };
    let result = o! {
        "summary": summary,
        "recovered": o! {
            "batch": id.clone(),
            "kind": kind,
            "ended": ended,
            "state": state,
            "counts": o! { "moved": r.moved.len(), "settled": r.ok, "left": r.failed.len(), "still_out_of_reach": r.still, "given_up": r.given_up },
            "items": items,
            "items_total": items_total,
            "left": left,
            "left_total": left_total,
            "more": items_total > limit || left_total > limit,
            "undo": if state == "done" || state == "partly_undone" { Some(id.clone()) } else { None },
        },
    };
    if whole {
        return Ok(Doc::ok(result));
    }
    // Items out of reach (a drive away) or left alone: the batch stays interrupted while any of
    // its items is unreached, and `recover` can be run again once they are back (`partial`).
    Ok(Doc::fail("partial", "Some items were recovered and some were left as they are (result says which).".into()).also("state", state).with(result))
}

fn history_cmd(p: &core::Parsed, env: &Env) -> Result<Doc, Doc> {
    // An id and --all never come together: core's `not_together`.
    if let Some(a) = p.args.first() {
        let Some(id) = a.to_str().filter(|s| is_batch_id(s)).map(String::from) else {
            return Err(Doc::from(core::usage(&APP, None, "That is not a batch id.", Some(a))));
        };
        return history_one(&journal(env, false)?, &id, limit(p, ITEMS_LIMIT));
    }
    let j = journal(env, false)?;
    let limit = limit(p, BATCHES_LIMIT);
    let all = p.flag("--all");
    // Batch files that do not read are said, never left out in silence.
    let (kept, damaged) = j.read_all().map_err(|e| Doc::fail("io", "VibeRename's journal folder could not be listed, so its batches are not known.".into()).also("path", path_j(j.dir())).also("detail", core::os_words(&e)))?;
    let summaries: HashMap<String, apply::Summary> = apply::summaries(&j, false).into_iter().map(|s| (s.id.clone(), s)).collect();
    let mut rows: Vec<J> = Vec::new();
    // Newest first, as the journal lists them; read once each (an unfinished one's `live` opens
    // its log, once).
    for b in kept {
        // An interrupted (or running) batch is always listed: it is what an
        // apply's refusal names and what recover settles. --all adds the undone ones and those
        // with nothing left to undo.
        if b.unfinished() {
            let waiting = b.waiting.as_ref().map(|w| {
                let why = match w.why {
                    apply::Reach::Away => "away",
                    apply::Reach::Other => "other_volume",
                    apply::Reach::Changed => "folder_changed",
                };
                o! { "reason": why, "at": w.at.clone(), "items": w.n }
            });
            rows.push(o! {
                "id": b.id.clone(),
                "time": rfc3339(b.time),
                "folder": b.folder.clone(),
                "state": batch_state(&j, &b),
                "kind": if b.state == apply::State::Undoing { "undo" } else { "rename" },
                "items": b.items.len(),
                "waiting": waiting,
                // A listing's look, for showing only: true, false, or null when it
                // cannot be told.
                "going": j.claim_seen(&b.id),
            });
            continue;
        }
        let Some(s) = summaries.get(&b.id) else { continue };
        if !all && (s.undone || !s.left) {
            continue;
        }
        rows.push(o! {
            "id": s.id.clone(),
            "time": rfc3339(s.time),
            "folder": s.folder.clone(),
            "state": batch_state(&j, &b),
            "files": s.files,
            "folders": s.folders,
            "partly_undone": s.partly,
            "given_up": s.given_up,
            "can_undo_now": s.blocked.is_none(),
            "blocked": s.blocked.as_deref().map(undo_state),
            "blocked_detail": s.blocked.clone(),
        });
    }
    let interrupted = rows.iter().filter(|r| r.get("kind").is_some()).count();
    let undoable = rows.iter().filter(|r| matches!(r.get("can_undo_now"), Some(J::Bool(true)))).count();
    let mut summary = format!("{} batches: {undoable} can be undone now, {interrupted} interrupted or running.", rows.len());
    if damaged > 0 {
        summary.push_str(&format!(" {damaged} more could not be read (damaged) and {} not listed.", if damaged == 1 { "is" } else { "are" }));
    }
    let (batches, total) = capped(rows, limit);
    Ok(Doc::ok(o! { "summary": summary, "batches": batches, "batches_total": total, "damaged": damaged, "more": total > limit }))
}

/// `history <id>`: one batch and its items, where each is by the journal (its log too, for one
/// cut short: read only).
fn history_one(j: &Journal, id: &str, limit: usize) -> Result<Doc, Doc> {
    let Some(b) = j.load(id) else {
        if j.holds(id) {
            return Err(Doc::fail("refused", "That batch's journal file is damaged.".into()).also("state", "damaged").also("value", id));
        }
        return Err(Doc::fail("not_found", "There is no batch with that id in the journal (the newest 20 are kept).".into()).also("value", id));
    };
    let cur = if b.unfinished() { j.replay(&b).0 } else { b.at.clone() };
    let now = apply::dirs_now(&b.items, &cur);
    let tos: Vec<String> = b.items.iter().map(|i| i.to.clone()).collect();
    let after = apply::dirs_now(&b.items, &tos);
    let rows: Vec<J> = b
        .items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let name = if cur[i] == it.from && it.from != it.to {
                "old"
            } else if cur[i] == it.to {
                "new"
            } else {
                "temporary"
            };
            o! {
                "from": path_j(&it.dir.join(&it.from)),
                "to": path_j(&after[i].join(&it.to)),
                "now": path_j(&now[i].join(&cur[i])),
                "name": name,
                "given_up": it.given_up,
            }
        })
        .collect();
    let (items, items_total) = capped(rows, limit);
    let renamed = b.items.iter().zip(&cur).filter(|(it, c)| **c == it.to && it.from != it.to).count();
    let summary = format!("The batch has {} items; {renamed} have their new names by the journal.", b.items.len());
    Ok(Doc::ok(
        o! { "summary": summary, "batch": o! {
            "id": b.id.clone(),
            "time": rfc3339(b.time),
            "folder": b.folder.clone(),
            "state": batch_state(j, &b),
            "kind": if b.state == apply::State::Undoing { "undo" } else { "rename" },
            "going": if b.unfinished() { J::from(j.claim_seen(id)) } else { J::Bool(false) },
            "counts": o! { "items": b.items.len(), "new_names": renamed },
            "items": items,
            "items_total": items_total,
            "more": items_total > limit,
        } },
    ))
}

/// The longest preset name `presets save` takes (the window's prompt has no limit; this bounds
/// what one line can put into the window's settings).
const PRESET_NAME_MAX: usize = 200;

/// `presets`, `presets save <name> --steps ...`, `presets delete <name>`.
fn presets_cmd(p: &core::Parsed, call: &core::Call, env: &Env) -> Result<Doc, Doc> {
    let bad = |s: &str, v: Option<&OsStr>| Doc::from(core::usage(&APP, None, s, v));
    let action = p.args.first().and_then(|a| a.to_str());
    let name = match p.args.get(1) {
        None => None,
        Some(n) => {
            // As the window's prompt takes it: blanks at either end dropped, an empty name nothing.
            let t = n.to_str().map(str::trim).filter(|t| !t.is_empty() && t.chars().count() <= PRESET_NAME_MAX && !t.chars().any(char::is_control));
            Some(t.ok_or_else(|| bad("A preset name is 1 to 200 characters, none of them control characters.", Some(n)))?.to_string())
        }
    };
    let steps = p.text("--steps");
    match (action, name, steps) {
        (None, None, None) => presets_list(env),
        (Some("save"), Some(name), Some(s)) => {
            let steps = parse_steps(&call.read_json("--steps", s, INPUT_CAP)?).map_err(|r| refusal(r, "usage"))?;
            preset_save(env, &name, steps)
        }
        (Some("delete"), Some(name), None) => preset_delete(env, &name),
        (Some("save"), _, _) => Err(bad("presets save needs a name and --steps.", None)),
        (Some("delete"), Some(_), Some(_)) => Err(bad("presets delete takes a name only, no --steps.", None)),
        (Some(_), _, _) => Err(bad("presets delete needs the preset's name.", None)),
        (None, _, _) => Err(bad("--steps goes with presets save.", None)),
    }
}

/// One write of the window's settings file (prefs.json) by a preset command: the newest file read
/// under the lock the window's settings store takes for its own writes (`store_lock::update_locked`,
/// `prefs::Store::locked`), the one change put on its presets, the whole written back; so neither
/// side drops the other's change. A file that does not read as the settings is never written.
fn prefs_update<T>(env: &Env, change: impl FnOnce(&mut Vec<crate::Preset>) -> Result<T, Doc>) -> Result<T, Doc> {
    use crate::store_lock::Refused as R;
    let path = env.config.join("prefs.json");
    let at = path_j(&path);
    make_data_root(env)?;
    crate::store_lock::update_locked::<Prefs, T, Doc>(&path, crate::store_lock::COMPANION_WAIT, PREFS_CAP, |p| change(&mut p.presets)).map_err(|e| match e {
        R::Declined(d) => d,
        R::Busy => Doc::fail("busy", "VibeRename's settings file (prefs.json) was being written for 5 s, so nothing was changed.".into()).also("state", "settings_busy").also("path", at),
        R::Damaged => Doc::fail("refused", "VibeRename's settings file (prefs.json) does not read as its settings, so nothing was changed.".into()).also("state", "damaged").also("path", at),
        other => Doc::fail("refused", "VibeRename's settings file (prefs.json) or its folder could not be written as a plain file of VibeRename's own on this PC, so nothing was changed.".into()).also("state", core::declared_state(&APP, other.word()).unwrap_or("unreadable")).also("path", at),
    })
}

/// A preset's steps as `--steps` takes them.
fn steps_j(steps: &[Step]) -> J {
    J::from_own(serde_json::to_value(steps).unwrap_or_default())
}

/// `presets save`: the window's Save preset (`controller::prompt_accepted`): a preset of that name
/// (case-blind) gets the steps and the name as typed, in its place; else the preset is added last.
fn preset_save(env: &Env, name: &str, steps: Vec<Step>) -> Result<Doc, Doc> {
    let new = crate::Preset { name: name.to_string(), steps };
    let kept = new.clone();
    let before = prefs_update(env, move |list| {
        Ok(match list.iter().position(|x| fold(&x.name) == fold(&new.name)) {
            Some(i) => Some(std::mem::replace(&mut list[i], new).steps),
            None => {
                list.push(new);
                None
            }
        })
    })?;
    let summary = if before.is_some() { "The preset was replaced with these steps." } else { "The steps were saved as a new preset." };
    Ok(Doc::ok(o! { "summary": summary, "preset": o! { "name": kept.name.clone(), "steps": steps_j(&kept.steps) }, "replaced": before.as_deref().map(steps_j) }))
}

/// `presets delete`: the window's Delete preset (`controller::preset_delete`), by name (case-blind).
fn preset_delete(env: &Env, name: &str) -> Result<Doc, Doc> {
    let gone = prefs_update(env, |list| match list.iter().position(|x| fold(&x.name) == fold(name)) {
        Some(i) => Ok(list.remove(i)),
        None => Err(Doc::fail("not_found", format!("There is no preset by that name ({EXE} presets lists them), so nothing was changed.")).also("value", name)),
    })?;
    Ok(Doc::ok(o! { "summary": "The preset was deleted.", "deleted": o! { "name": gone.name.clone(), "steps": steps_j(&gone.steps) } }))
}

fn presets_list(env: &Env) -> Result<Doc, Doc> {
    let all = presets(env)?;
    let rows: Vec<J> = all.iter().map(|p| o! { "name": p.name.clone(), "steps": J::from_own(serde_json::to_value(&p.steps).unwrap_or_default()) }).collect();
    Ok(Doc::ok(o! { "summary": format!("{} presets are saved in the window.", rows.len()), "presets": rows }))
}

// ---------- background applies: `start apply` on the family's run module (the vibeware-cli library's `cli_runs`) ----------

/// The internal command a detached copy is started with (never in help).
pub const CHILD: &str = "_detached";
/// `start apply`: one live at a time per app (a second answers `busy` with the live id).
const RUN_CAP: usize = 1;
/// The most rows a detached apply's run file lists (`start apply --limit`'s ceiling), and the most
/// a run file may hold: above the biggest one such a run writes (200 rows of two paths of at most
/// 32 767 characters each, JSON-escaped), so a run never locks its own `status` out.
const RUN_LIMIT_MAX: usize = 200;
const RUN_FILE_CAP: u64 = 96 << 20;
/// How often a running copy rewrites its run file at most for progress, and at least (its
/// heartbeat: inside the module's `SAVE_EVERY_MS`, also while the plan is checked).
const RUN_SAVE_MS: u64 = 1000;
const RUN_BEAT_MS: u64 = 4000;
/// How often the copy looks for a stop request between items.
const STOP_LOOK_MS: u64 = 100;
/// `runs`: rows listed by default.
const RUNS_LIMIT: usize = 20;
/// Reason codes a rebuilt report may carry (`item_reason`'s words).
const REASONS: [&str; 23] = [
    "away", "other_volume", "folder_changed", "renamed_since", "replaced", "changed", "folder_left", "ambiguous", "not_found", "unknown", "stranded", "put_back", "taken", "in_use", "denied", "gone",
    "write_protected", "name_refused", "too_long", "journal", "failed", "renamed", "left_out",
];
/// Error codes a rebuilt run file may carry.
const RUN_ERRORS: [&str; 9] = ["partial", "io", "changed", "refused", "busy", "not_found", "stopped", "usage", "internal"];

/// The run module's view of VibeRename: its word, its runs folder (`<local_data>\runs`), one live
/// run, a read cap above its biggest run file, one state of its own (`interrupted`: a run whose
/// copy died mid-way, settled by `status` or `runs`; not going, never resumed), and whether the
/// companion is elevated (or cannot tell: then a link at the runs folder is refused).
fn runs_config(env: &Env) -> runs::Config {
    runs_config_at(&env.local_data)
}

fn runs_config_at(local_data: &Path) -> runs::Config {
    let mut c = runs::Config::new(APP_NAME, local_data.join("runs"), CHILD);
    c.cap = RUN_CAP;
    c.read_cap = RUN_FILE_CAP;
    c.states = &["interrupted"];
    c.elevated = guard::elevation() != Some(false);
    c
}

/// VibeRename's sentence for a refusal of the run module, by its state word (the module's own
/// sentence stands for a word not listed here).
fn run_refusal_message(state: &str) -> Option<&'static str> {
    Some(match state {
        "cap" => "A background apply is going on already; one runs at a time (error.items names it).",
        "running" => "That background apply is still going on.",
        "gone" => "That background apply's process has ended without finishing its run file.",
        "not_run_file" => "That is not a VibeRename run file.",
        "moved" => "The run file's folder is no longer the one the background apply was started in, so it was not touched.",
        "record_broken" => "The background apply's record of where its run file is cannot be read, so it was not touched.",
        "bad_settle" => "VibeRename tried to mark a run in a state that is not an ended one; this is a bug.",
        "needs_admin" => "That background apply's process can only be ended by an elevated companion.",
        "live_run" => "That run file belongs to a background apply that is still going on.",
        "lock_broken" => "The background apply's lock file is not one VibeRename made, so nothing was done.",
        "slot_broken" => "A slot file in VibeRename's runs folder is not one it made, so nothing was started.",
        "not_begun" => "The background apply did not begin in time.",
        "ended_at_start" => "The background apply ended before it began.",
        "not_prepared" => "The background apply takes over only a run file that start prepared.",
        "not_ours" => "That run's process is no longer VibeRename's companion, so it was not ended.",
        "not_ended" => "That background apply's process could not be ended.",
        "bad_config" => "VibeRename's run settings do not fit together; this is a bug.",
        "link" => "VibeRename's runs folder leads elsewhere through a link, which an elevated companion does not follow.",
        "place_refused" => "The background apply's run file may not go there, so nothing was started.",
        "other_build" => "That background apply's process runs another build of VibeRename's companion (an update came in while it ran), so it was not ended.",
        "place_moved" => "The run file's folder is no longer the one the background apply announced, so nothing more is saved there.",
        "place_unpinned" => "The run file's folder could not be held for the background apply, so nothing was started.",
        _ => return None,
    })
}

/// What the run module needs from VibeRename: its error (a `Doc`), core's input reader for a run
/// file it reads (the path rule, then the guard's capped reader), the rule for the file a copy
/// writes, waits, the copy itself.
struct RunHost<'a, 'e, 'c> {
    env: &'a Env<'e>,
    call: &'a core::Call<'c>,
}

impl runs::Host for RunHost<'_, '_, '_> {
    type Err = Doc;
    fn refuse(&self, r: runs::Refusal) -> Doc {
        let message = r.state.as_deref().and_then(run_refusal_message).unwrap_or(r.message);
        let mut d = Doc::fail(r.code, message.into());
        if let Some(s) = r.state {
            d = d.also("state", s);
        }
        if let Some(p) = r.path {
            d = d.also("path", path_j(&p));
        }
        if !r.items.is_empty() {
            d = d.also("items", J::Arr(r.items.into_iter().map(J::from).collect()));
        }
        if let Some(x) = r.detail {
            d = d.also("detail", x);
        }
        d
    }
    fn read(&self, path: &Path, cap: u64, _what: &'static str) -> Result<Vec<u8>, Doc> {
        self.call.read_input("run", path.as_os_str(), cap).map_err(Doc::from)
    }
    fn check_output(&self, path: &Path) -> Result<(), Doc> {
        // A copy writes its own run file: `<runs folder>\<id>.json`, or the place start's --out
        // gave, judged again by the guard as start judged it (the path rule, then the output rule:
        // a .json file, its folder there and not protected; the file start put there replaced).
        let cfg = runs_config(self.env);
        let in_runs = path.parent() == Some(cfg.dir.as_path()) && path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")).is_some_and(runs::is_id);
        if in_runs {
            return Ok(());
        }
        let refuse = |r: PathRefusal| Doc::fail("refused", "The background apply's run file may not go there.".into()).also("state", r.word()).also("path", path_j(path));
        let c = guard::check_path(path, &cwd(), self.env.places).map_err(refuse)?;
        guard::check_output(&c, &[".json"], true, &Protected::for_this_process(own(self.env)), self.env.probe).map_err(refuse)
    }
    fn pause(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
    fn spawn(&self, args: &[OsString], dir: &Path) -> Result<runs::Process, String> {
        (self.env.spawn)(args, dir)
    }
    fn alive(&self, pid: u32, started: Option<i64>) -> bool {
        (self.env.alive)(pid, started)
    }
}

/// What a detached apply's run file says: written by the copy (`run_doc`), rebuilt from typed,
/// re-validated fields by `status` and `runs` (`rebuild_run`), never reprinted.
#[derive(Clone, Debug, PartialEq)]
struct RunNow {
    id: String,
    pid: Option<u32>,
    pid_started: Option<i64>,
    plan: String,
    limit: usize,
    state: &'static str,
    done: usize,
    total: Option<usize>,
    batch: Option<String>,
    /// At the end: apply's own report (`apply_report`'s `applied`), at most `limit` rows.
    applied: Option<J>,
    /// The apply's error: its code, its state word, the batches it names.
    error: Option<(&'static str, Option<String>, Vec<String>)>,
    /// The copy has written its last save (the heartbeat writes nothing after it).
    ended: bool,
}

/// The fixed sentence for a run's error code (the file's own text is never shown).
fn run_error_message(code: &str) -> &'static str {
    match code {
        "partial" => "The apply did part of its work (result says what); error.state and error.items say what waits.",
        "io" => "The apply could not be carried out; nothing more was renamed.",
        "changed" => "Items changed since the plan was made, so nothing was renamed.",
        "refused" => "The apply was refused (error.state says why), so nothing was renamed.",
        "busy" => "Another VibeRename was running over these items, so nothing was renamed.",
        "not_found" => "The plan was not found, so nothing was renamed.",
        "stopped" => "The apply was asked to stop before it renamed anything, so nothing was renamed.",
        "internal" => BUG,
        _ => "The apply did not run.",
    }
}

/// A run's summary, from its numbers only.
fn run_summary(r: &RunNow) -> String {
    let counts = r.applied.as_ref().and_then(|a| match a {
        J::Obj(v) => v.iter().find(|(k, _)| *k == "counts").map(|(_, c)| c.clone()),
        _ => None,
    });
    let num = |c: &Option<J>, k: &str| match c {
        Some(J::Obj(v)) => v.iter().find(|(x, _)| *x == k).and_then(|(_, n)| if let J::Uint(n) = n { Some(*n) } else { None }).unwrap_or(0),
        _ => 0,
    };
    let total = r.total.map_or_else(|| "?".to_string(), |t| t.to_string());
    // Progress is saved at most once a second (RUN_SAVE_MS): while running, and for a run ended
    // from outside, the count is a floor. A stop saves the count it stopped at.
    let after_rename = r.error.as_ref().is_some_and(|e| e.1.as_deref() == Some("ended_after_rename"));
    match r.state {
        "waiting" => "The background apply is starting.".into(),
        "running" if r.total.is_none() => "The background apply is checking the plan.".into(),
        "running" => format!("The background apply has renamed at least {} of {total} items so far.", r.done),
        "done" => format!("The background apply ended: {} items renamed, {} not.", num(&counts, "renamed"), num(&counts, "failed")),
        "stopped" if r.batch.is_some() => format!("The background apply stopped after {} of {total} items; its batch is interrupted.", r.done),
        "stopped" => "The background apply stopped before it renamed anything.".into(),
        "interrupted" => format!("The background apply ended from outside after at least {} of {total} items; its batch is interrupted.", r.done),
        "failed" if after_rename => "The background apply was ended from outside after its renames were done, before it saved its report; its batch is done (history lists it, undo takes it back).".into(),
        _ => "The background apply ended without renaming anything.".into(),
    }
}

/// A run file's whole document: the family's envelope (command `start`), the run's state, its
/// id, pid and start, plan and limit, progress counts, its batch, and at the end apply's report.
fn run_doc(r: &RunNow) -> Vec<u8> {
    let result = o! {
        "summary": run_summary(r),
        "state": r.state,
        "run": o! {
            "id": r.id.clone(),
            "pid": r.pid,
            "pid_started": r.pid_started.map_or(J::Null, J::Int),
            "plan": r.plan.clone(),
            "limit": r.limit,
        },
        "progress": o! { "done": r.done, "total": r.total },
        "batch": r.batch.clone(),
        "applied": r.applied.clone(),
    };
    // The state word as the run module took it (`runs::word_ok`): one declared here, else left out.
    let error = r.error.as_ref().map(|(code, state, batches)| core::Failure {
        state: state.as_deref().and_then(|s| core::declared_state(&APP, s)),
        items: batches.iter().map(|b| core::J::obj(vec![("batch", b.as_str().into())])).collect(),
        ..core::Failure::new(code, run_error_message(code))
    });
    core::render(&APP, guard::elevation(), Some("start"), Some(&result), error.as_ref()).into_bytes()
}

/// A run file's document rebuilt from typed, re-validated fields (ids by their form, numbers as
/// numbers, codes from the app's own lists, paths as data); None when it is not one of ours.
fn rebuild_run(v: &serde_json::Value, cfg: &runs::Config) -> Option<RunNow> {
    let r = v.get("result")?;
    let state = cfg.state(r.get("state")?.as_str()?)?.word();
    let run = r.get("run")?;
    let id = run.get("id")?.as_str().filter(|s| runs::is_id(s))?.to_string();
    let pid = run.get("pid").and_then(|p| p.as_u64()).and_then(|p| u32::try_from(p).ok());
    let pid_started = run.get("pid_started").and_then(|p| p.as_i64());
    let plan = run.get("plan")?.as_str().filter(|s| is_plan_id(s))?.to_string();
    let limit = usize::try_from(run.get("limit")?.as_u64()?).ok().filter(|l| *l <= RUN_LIMIT_MAX)?;
    let progress = r.get("progress")?;
    let done = usize::try_from(progress.get("done")?.as_u64()?).ok()?;
    let total = progress.get("total").and_then(|t| t.as_u64()).and_then(|t| usize::try_from(t).ok());
    let batch = r.get("batch").and_then(|b| b.as_str()).filter(|b| is_batch_id(b)).map(String::from);
    let applied = match r.get("applied") {
        None | Some(serde_json::Value::Null) => None,
        Some(a) => Some(rebuild_applied(a, limit)?),
    };
    let error = match v.get("error") {
        None => None,
        Some(e) => {
            let code = RUN_ERRORS.into_iter().find(|c| e.get("code").and_then(|x| x.as_str()) == Some(*c))?;
            let state = e.get("state").and_then(|s| s.as_str()).filter(|s| runs::word_ok(s)).map(String::from);
            let batches = e.get("items").and_then(|i| i.as_array()).map(|a| a.iter().filter_map(|i| i.get("batch").and_then(|b| b.as_str()).filter(|b| is_batch_id(b)).map(String::from)).take(8).collect()).unwrap_or_default();
            Some((code, state, batches))
        }
    };
    Some(RunNow { id, pid, pid_started, plan, limit, state, done, total, batch, applied, error, ended: false })
}

/// apply's report from a run file, rebuilt: the plan and undo ids by their form, the counts as
/// numbers, at most `limit` rows of { from, to, result, reason } (paths as data, the result and
/// reason from the app's own words; the engine's notes are not passed on).
fn rebuild_applied(a: &serde_json::Value, limit: usize) -> Option<J> {
    let plan = a.get("plan")?.as_str().filter(|s| is_plan_id(s))?.to_string();
    let undo = a.get("undo").and_then(|u| u.as_str()).filter(|u| is_batch_id(u)).map(String::from);
    let counts = a.get("counts")?;
    let (renamed, failed) = (counts.get("renamed")?.as_u64()?, counts.get("failed")?.as_u64()?);
    let mut items = Vec::new();
    for i in a.get("items")?.as_array()?.iter().take(limit) {
        let result = ["renamed", "failed"].into_iter().find(|w| i.get("result").and_then(|x| x.as_str()) == Some(*w))?;
        let reason = i.get("reason").and_then(|x| x.as_str()).and_then(|x| REASONS.into_iter().find(|w| *w == x));
        items.push(o! { "from": i.get("from")?.as_str()?, "to": i.get("to")?.as_str()?, "result": result, "reason": reason });
    }
    let items_total = a.get("items_total")?.as_u64()?;
    Some(o! { "plan": plan, "undo": undo, "counts": o! { "renamed": renamed, "failed": failed }, "items": J::Arr(items), "items_total": items_total, "more": items_total > limit as u64 })
}

/// The local time now as `YYYYMMDD-HHMMSS` (a run id's start).
fn run_stamp() -> String {
    match fsx::local_stamp(fsx::now_ft()) {
        Some(s) => format!("{:04}{:02}{:02}-{:02}{:02}{:02}", s.year, s.month, s.day, s.hour, s.minute, s.second),
        None => "19700101-000000".into(),
    }
}

/// The plan `start apply` and its copy may begin with: one apply reads (`load_plan`: its id, age
/// and form), ready, and not applied already (its mark, when there, still only `claimed`; `apply`
/// itself judges that one). The cheap checks; `apply` repeats every check of its own.
fn plan_usable(env: &Env, id: &str) -> Result<PlanFile, Doc> {
    let (plan, plans) = load_plan(OsStr::new(id), env)?;
    if !plan.ready {
        return Err(Doc::fail("refused", "This plan is not ready (it has conflicts or invalid names, or nothing to rename), so nothing was started.".into()).also("state", "not_ready"));
    }
    let mark = format!("{}.applied", plan.id);
    let field = |b: &[u8], k: &str| serde_json::from_slice::<serde_json::Value>(b).ok().and_then(|v| v.get(k).and_then(|s| s.as_str()).map(String::from));
    let running = || Doc::fail("busy", "This plan's apply is running right now, so nothing was started.".into()).also("state", "running");
    match plans.read_capped(&mark, 4096) {
        Err(ReadRefusal::Missing) => Ok(plan),
        Ok(b) if field(&b, "state").as_deref() == Some("claimed") => Ok(plan),
        // Its apply is under way right now (the batch run, or the plan's lock held): busy, not
        // applied already.
        Ok(b) if field(&b, "state").as_deref() == Some("started") => {
            let live = match field(&b, "batch").filter(|id| is_batch_id(id)) {
                Some(batch) => journal(env, false)?.live(&batch),
                None => false,
            };
            if live || lock_held(&plans, &plan.id) { Err(running()) } else { Err(applied_already()) }
        }
        _ => Err(applied_already()),
    }
}

/// `start`'s refusal of a plan applied already.
fn applied_already() -> Doc {
    Doc::fail("refused", "This plan was applied already: a plan is applied once. Make a new plan.".into()).also("state", "done")
}

/// Is the plan's `<id>.lock` held by an apply now (`plan_lock`)? The companion's own lock file,
/// opened as itself by the held plans folder's handle (`open_at`: a link there is refused, never
/// followed): a read open of a lock held with no sharing is a sharing violation (32). Nothing is
/// made or taken.
fn lock_held(plans: &OwnFolder, id: &str) -> bool {
    matches!(guard::open_at(plans.held(), OsStr::new(&format!("{id}.lock"))), Err(ReadRefusal::Io(e)) if e.raw_os_error() == Some(32))
}

/// `start apply <plan id> [--limit N] [--out <run file> [--overwrite]]`: the plan checked as
/// `apply` reads it, then a detached copy started (`cli_runs::start`; one live at a time, else
/// `busy` with the live id) with apply's own line (`core::command_line`). Answers at once. start's
/// `--out` (core's, checked through the guard before this runs) is where the run file goes.
fn start_cmd(p: &core::Parsed, call: &core::Call, env: &mut Env) -> Result<Doc, Doc> {
    // --limit within 200: prepare.
    let limit = limit(p, ITEMS_LIMIT);
    // The plan read now as apply reads it: an id that is none, a plan gone, not ready or applied
    // already is answered here, before a copy starts (the copy asks again, `detached`).
    let plan = plan_usable(env, &p.args[0].to_string_lossy())?;
    make_data_root(env)?;
    let cfg = runs_config(env);
    let host = RunHost { env, call };
    let id_plan = plan.id.clone();
    let place = call.file("--out").map(|f| engine(&f.path));
    let first = |id: &str, _: &Path| run_doc(&RunNow { id: id.into(), pid: None, pid_started: None, plan: id_plan.clone(), limit, state: "waiting", done: 0, total: None, batch: None, applied: None, error: None, ended: false });
    // apply's own line, its paths absolute (core's `command_line`; start's --out left out).
    let line = core::command_line(p, &call.world.cwd);
    let args = |_: &str, _: &Path| line.clone();
    let s = runs::start(&cfg, &host, runs::Detach { place: place.as_deref().map(|f| (f, call.overwrite)), stamp: run_stamp(), first: &first, args: &args })?;
    let run = o! { "id": s.id.as_str(), "file": path_j(&s.file), "pid": s.pid, "pid_started": s.pid_started.map_or(J::Null, J::Int), "plan": plan.id.as_str() };
    Ok(Doc::ok(o! { "summary": "A background apply of the plan has started.", "run": run }))
}

/// The copy's run state, its lock taken (a panic elsewhere does not keep it from the end).
fn lock_run(m: &Mutex<RunNow>) -> std::sync::MutexGuard<'_, RunNow> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A failed run file for the panic hook (`cli_runs::panic_mark`), kept current by the copy.
static PANIC_DOC: Mutex<Option<Vec<u8>>> = Mutex::new(None);

/// The copy's save: the run file whole (`cli_runs::save`), and the panic hook's failed version.
fn run_save(file: &Path, r: &RunNow) {
    let _ = runs::save(file, &run_doc(r));
    let failed = RunNow { state: "failed", error: Some(("internal", None, Vec::new())), ..r.clone() };
    if let Ok(mut g) = PANIC_DOC.lock() {
        *g = Some(run_doc(&failed));
    }
}

/// The detached copy: `_detached <id> <file> apply <plan id> [--limit N]` (core parsed it against
/// apply's own table). It takes over only the file `start` prepared and holds a slot and the run's
/// lock (`cli_runs::take_over`), then runs apply with progress in its run file (counts only while
/// it runs; the report at the end), a heartbeat, and a stop looked for between items: a stop ends
/// it there as a kill would (the batch interrupted, `recover` the way on). Its stdout is nobody's:
/// the run file is its answer.
fn detached(p: &core::Parsed, call: &core::Call, env: &mut Env) -> Doc {
    let bad = || Doc::from(core::usage(&APP, None, "The background apply was started with arguments it cannot read.", None));
    let id = p.via_args.first().and_then(|s| s.to_str()).filter(|s| runs::is_id(s)).map(String::from);
    let plan = p.args.first().and_then(|s| s.to_str()).filter(|s| is_plan_id(s)).map(String::from);
    // --limit within 200: `prepare`.
    let limit = limit(p, ITEMS_LIMIT);
    let (Some(id), Some(file), Some(plan)) = (id, p.via_args.get(1), plan) else { return bad() };
    let c = runs::Child { id, file: PathBuf::from(file), command: "apply".into(), rest: p.args.clone() };
    let cfg = runs_config(env);
    // VibeRename's own checks first (the plan may have gone, become damaged or been applied since
    // `start`): a refusal goes back to `start` as its answer (`refuse_start`), before the copy
    // takes its place, so `start` never says ok for an apply that cannot begin.
    if let Err(d) = plan_usable(env, &plan) {
        let code = d.error.as_ref().map_or("refused", |e| e.code);
        let mut r = runs::Refusal::new(code, "The background apply did not begin.");
        if let Some(s) = d.error.as_ref().and_then(|e| e.state) {
            r = r.state(s);
        }
        runs::refuse_start(&cfg, &c.id, &r);
        return d;
    }
    let taken = match runs::take_over(&cfg, &RunHost { env, call }, &c, false) {
        Ok(t) => t,
        Err(d) => return d,
    };
    let now = std::sync::Arc::new(Mutex::new(RunNow {
        id: c.id.clone(),
        pid: Some(std::process::id()),
        pid_started: runs::own_start(),
        plan: plan.clone(),
        limit,
        state: "running",
        done: 0,
        total: None,
        batch: None,
        applied: None,
        error: None,
        ended: false,
    }));
    run_save(&c.file, &lock_run(&now));
    #[cfg(feature = "dev-hooks")]
    if std::env::var_os("VIBERENAME_DEV_PANIC_RUN").is_some() {
        panic!("a panic on request in a background apply (VIBERENAME_DEV_PANIC_RUN)");
    }
    // The heartbeat: the file rewritten every RUN_BEAT_MS while the run lives, the plan's checks
    // included, so it never looks stale while it works; nothing after the last save.
    let beat = {
        let (now, file) = (now.clone(), c.file.clone());
        std::thread::spawn(move || {
            let mut slept = 0;
            loop {
                std::thread::sleep(Duration::from_millis(STOP_LOOK_MS));
                slept += STOP_LOOK_MS;
                // The run's own end, or its frame gone (a panic unwound it, as a kill ends it).
                if std::sync::Arc::strong_count(&now) == 1 {
                    return;
                }
                let g = now.lock().unwrap_or_else(|e| e.into_inner());
                if g.ended {
                    return;
                }
                if slept >= RUN_BEAT_MS {
                    slept = 0;
                    run_save(&file, &g);
                }
            }
        })
    };
    let halt = env.halt;
    let (file, id) = (c.file.clone(), c.id.clone());
    let stop_asked = || runs::pending(&cfg, &id, "stop");
    let mut last_save = Instant::now();
    let mut last_look = Instant::now();
    let doc = {
        let mut begin = |batch: &str, total: usize| {
            let mut g = lock_run(&now);
            g.batch = Some(batch.to_string());
            g.total = Some(total);
            run_save(&file, &g);
        };
        let mut progress = |done: usize, total: usize| {
            {
                let mut g = lock_run(&now);
                g.done = done;
                g.total = Some(total);
                if last_save.elapsed() >= Duration::from_millis(RUN_SAVE_MS) {
                    last_save = Instant::now();
                    run_save(&file, &g);
                }
            }
            if last_look.elapsed() >= Duration::from_millis(STOP_LOOK_MS) {
                last_look = Instant::now();
                if stop_asked() {
                    // Stopped between two items: the run file says so, the stop is answered, and
                    // the process ends here as a kill would: the batch waits as interrupted.
                    let mut g = lock_run(&now);
                    g.state = "stopped";
                    g.error = Some(("partial", Some("interrupted".into()), g.batch.iter().cloned().collect()));
                    g.ended = true;
                    run_save(&file, &g);
                    drop(g);
                    runs::finish(&cfg, &id, runs::RunState::Stopped);
                    halt(1);
                    panic!("the background apply was stopped");
                }
            }
        };
        let r = apply_plan(OsStr::new(&plan), limit, env, &mut Hooks { begin: &mut begin, progress: &mut progress, stop: &stop_asked });
        r.unwrap_or_else(|d| d)
    };
    // The end: apply's own report and error into the run file, its last save.
    let applied = match &doc.result {
        Some(J::Obj(v)) => v.iter().find(|(k, _)| *k == "applied").map(|(_, a)| a.clone()),
        _ => None,
    };
    let error = doc.error.as_ref().map(|e| {
        let batches = e.items.iter().filter_map(|i| i.get("batch").and_then(core::J::as_str).map(String::from)).collect();
        (e.code, e.state.map(String::from), batches)
    });
    let state = if applied.is_some() {
        runs::RunState::Done
    } else if doc.error.as_ref().is_some_and(|e| e.code == "stopped") {
        runs::RunState::Stopped
    } else {
        runs::RunState::Failed
    };
    {
        let mut g = lock_run(&now);
        g.applied = applied;
        g.error = error;
        g.state = state.word();
        g.ended = true;
        run_save(&file, &g);
    }
    runs::finish(&cfg, &id, state);
    let _ = beat.join();
    drop(taken);
    doc
}

/// A dead copy's run settled (`cli_runs::settle`: the module takes the run's lock itself, the
/// proof that no copy holds it): the file rewritten from the rebuilt run, `interrupted` with its
/// batch when renaming had begun (the batch waits as interrupted; `recover` is the way on),
/// `failed` before that (nothing renamed). Every reader says the same from then on. Done where
/// `status` and `runs` find a going run that a copy took over (its file names a pid) and whose
/// copy is gone, and after `stop` ended a copy from outside; only for a run file in the runs folder
/// (never a file a caller named). A run still `waiting` with no pid is left alone: its copy may
/// be about to take it. What `settle` did (`Rewritten`: settled now; `Ended`: it had ended), or
/// None when the module refused.
fn settle_dead(cfg: &runs::Config, host: &RunHost, id: &str) -> Option<runs::Settle> {
    let Ok(j) = journal(host.env, false) else { return None };
    let rewrite = |rf: &runs::RunFile| -> runs::Settled {
        let mut r = rebuild_run(&rf.doc, cfg).filter(|r| r.id == id)?;
        // What the journal says of the run's batch: interrupted only when it holds the batch and
        // it is unfinished. A batch never saved (the copy died before its first save) renamed
        // nothing; a finished one (the copy died after the renames, before its last save) did
        // all it was going to: both are failed runs, the batch kept, and the second says so.
        let batch = r.batch.as_deref().and_then(|b| j.load(b));
        match batch {
            Some(b) if b.unfinished() => {
                r.state = "interrupted";
                r.error = Some(("partial", Some("interrupted".into()), vec![b.id.clone()]));
                Some((runs::RunState::Other("interrupted"), run_doc(&r)))
            }
            Some(b) => {
                r.state = "failed";
                r.error = Some(("io", Some("ended_after_rename".into()), vec![b.id.clone()]));
                Some((runs::RunState::Failed, run_doc(&r)))
            }
            None => {
                r.state = "failed";
                r.error = Some(("io", Some("ended_outside".into()), r.batch.iter().cloned().collect()));
                Some((runs::RunState::Failed, run_doc(&r)))
            }
        }
    };
    runs::settle(cfg, host, id, &rewrite).ok()
}

/// `status <run id or file>`: the run file rebuilt from typed fields (`rebuild_run`), the summary
/// made again from its numbers (`cli_runs::status`: by id it must be that run's own file). `stale`:
/// going, and its copy no longer holds the run's lock (killed); such a run in the runs folder is
/// settled first (`settle_dead`: `interrupted` with its batch), and `settled` says so. `quiet_ms`:
/// how long the file has been quiet. `batch_state` from the journal; `source: file` for a file
/// named by path.
fn status_cmd(p: &core::Parsed, call: &core::Call, env: &Env) -> Result<Doc, Doc> {
    let cfg = runs_config(env);
    let host = RunHost { env, call };
    let mut st = runs::status(&cfg, &host, &p.args[0])?;
    let mut settled = false;
    if st.stale()
        && st.run.pid.is_some()
        && let runs::Source::Id(id) = &st.source
        && matches!(settle_dead(&cfg, &host, id), Some(runs::Settle::Rewritten(_)))
    {
        settled = true;
        st = runs::status(&cfg, &host, &p.args[0])?;
    }
    let not_ours = || Doc::fail("refused", "That is not a VibeRename run file.".into()).also("state", "not_run_file").also("path", path_j(&st.file));
    let r = rebuild_run(&st.run.doc, &cfg).ok_or_else(not_ours)?;
    let j = journal(env, false)?;
    let batch_state = r.batch.as_deref().map(|b| match j.load(b) {
        Some(batch) => batch_state(&j, &batch),
        None if j.holds(b) => "damaged",
        None => "closed",
    });
    let mut v = vec![
        ("summary", J::from(run_summary(&r))),
        ("state", J::from(r.state)),
        ("stale", J::Bool(st.stale())),
        ("quiet_ms", J::from(st.run.quiet_ms())),
        ("settled", J::Bool(settled)),
        ("run", o! { "id": r.id.as_str(), "file": path_j(&st.file), "pid": r.pid, "pid_started": r.pid_started.map_or(J::Null, J::Int), "plan": r.plan.as_str(), "limit": r.limit }),
        ("progress", o! { "done": r.done, "total": r.total }),
        ("batch", J::from(r.batch.clone())),
        ("batch_state", J::from(batch_state)),
        ("applied", J::from(r.applied.clone())),
    ];
    if let Some((code, state, batches)) = &r.error {
        let mut e = vec![("code", J::from(*code)), ("message", J::from(run_error_message(code))), ("state", J::from(state.clone()))];
        if !batches.is_empty() {
            e.push(("items", J::Arr(batches.iter().map(|b| o! { "batch": b.as_str() }).collect())));
        }
        v.push(("error", J::obj(e)));
    }
    if st.source == runs::Source::File {
        v.push(("source", J::from("file")));
    }
    Ok(Doc::ok(J::obj(v)))
}

/// A run id as `stop` takes it: an id only, never a file.
fn run_id(a: &OsStr) -> Result<String, Doc> {
    a.to_str().filter(|s| runs::is_id(s)).map(String::from).ok_or_else(|| Doc::from(core::usage(&APP, None, "That is not a run id (YYYYMMDD-HHMMSS-xxxx, as start printed it).", Some(a))))
}

/// `stop <run id>`: the run asked to stop between items (worked from the id alone); a run that
/// has ended already answers its state. A copy that does not answer within 10 seconds (a rename
/// blocked on a share that does not answer, or the plan's checks on a big plan) is ended from
/// outside (`cli_runs::end_copy`: only this very exe, its pid and start checked) and its run
/// settled: an apply ended that way is exactly a killed one, its batch interrupted, and `recover`
/// settles it. A run whose batch waits as interrupted answers `partial`, `error.state`
/// interrupted, the batch in `error.items`.
fn stop_cmd(p: &core::Parsed, call: &core::Call, env: &Env) -> Result<Doc, Doc> {
    let id = run_id(&p.args[0])?;
    let cfg = runs_config(env);
    let host = RunHost { env, call };
    let mut ended_outside = false;
    let state = match runs::stop(&cfg, &host, &id)? {
        runs::Asked::Answer(state) => state,
        runs::Asked::Ended(s) => s.word().to_string(),
        runs::Asked::NoAnswer { state, quiet_ms } => match runs::end_copy(&cfg, &host, &id) {
            // Gone now: ended from outside, or it ended by itself meanwhile (then its own final
            // state stands, and `settle` leaves it untouched).
            Ok(()) => match runs::final_state(&cfg, &id) {
                Some(s) => s.word().to_string(),
                None => {
                    ended_outside = true;
                    let settled = match settle_dead(&cfg, &host, &id) {
                        Some(runs::Settle::Rewritten(s) | runs::Settle::Ended(s)) => Some(s),
                        _ => runs::final_state(&cfg, &id),
                    };
                    settled.map_or("failed", runs::RunState::word).to_string()
                }
            },
            // A copy this companion may not open (an elevated one): refused, never a way round it.
            Err(d) if d.error.as_ref().is_some_and(|e| e.state == Some("needs_admin")) => {
                return Ok(Doc::fail("refused", "The run did not answer within 10 seconds, and its process can only be ended by an elevated companion.".into())
                    .also("state", "needs_admin")
                    .with(o! { "id": id.as_str(), "state": state.map(runs::RunState::word), "quiet_ms": quiet_ms }));
            }
            Err(_) => {
                return Ok(Doc::fail("busy", "The run was asked to stop and has not answered within 10 seconds, and it could not be ended from outside.".into())
                    .also("state", "not_finished")
                    .with(o! { "id": id.as_str(), "state": state.map(runs::RunState::word), "quiet_ms": quiet_ms }));
            }
        },
    };
    // The run as status reads it (its own file, by id).
    let r = runs::status(&cfg, &host, OsStr::new(&id)).ok().and_then(|st| rebuild_run(&st.run.doc, &cfg));
    let batch = r.and_then(|r| r.batch);
    let result = o! { "id": id.as_str(), "state": state.as_str(), "batch": batch.clone(), "ended_outside": ended_outside };
    // Its batch still waits as interrupted (stopped mid-way, ended from outside, killed): partial.
    let j = journal(env, false)?;
    match batch.filter(|b| j.load(b).is_some_and(|b| b.unfinished())) {
        Some(batch) => Ok(Doc::fail("partial", "The background apply ended between items; its batch waits as interrupted (error.items names it).".into()).also("state", "interrupted").also("items", J::Arr(vec![o! { "batch": batch.as_str() }])).with(result)),
        None => Ok(Doc::ok(result)),
    }
}

/// `runs`: the run files in the runs folder, newest first, each rebuilt (`rebuild_run`); a going
/// run whose copy is gone is settled as it is listed (`settle_dead`). A runs folder that cannot be
/// held as itself (a link) is refused, never listed as empty; one that is not there is no runs.
fn runs_cmd(p: &core::Parsed, call: &core::Call, env: &Env) -> Result<Doc, Doc> {
    let limit = limit(p, RUNS_LIMIT);
    let cfg = runs_config(env);
    let host = RunHost { env, call };
    let listing = runs::list_checked(&cfg, &host, limit, |id, file, run, held| {
        let rewritten = run.stale(held) && run.pid.is_some() && matches!(settle_dead(&cfg, &host, id), Some(runs::Settle::Rewritten(_)));
        let run = if rewritten { runs::read_run(&cfg, &host, file).ok()? } else { run };
        let stale = run.stale(runs::held(&cfg, id));
        let r = rebuild_run(&run.doc, &cfg).filter(|r| r.id == id)?;
        Some(o! { "id": id, "file": path_j(file), "state": r.state, "stale": stale, "quiet_ms": run.quiet_ms(), "plan": r.plan.as_str(), "batch": r.batch.clone(), "progress": o! { "done": r.done, "total": r.total }, "summary": run_summary(&r) })
    })?;
    Ok(Doc::ok(runs_result(listing)))
}

/// `runs`' result from the listing. `cut`: the runs folder held more entries than one listing
/// reads, so `runs_total` counts only the runs among those read (there are at least that many).
fn runs_result(listing: runs::Listing<J>) -> J {
    o! { "runs": J::Arr(listing.rows), "runs_total": listing.total, "cut": listing.cut, "skipped": listing.skipped, "more": listing.more }
}

// ---------- time ----------

/// Unix seconds as local time with its offset (RFC 3339): core's `rfc3339`; None (shown as
/// `null`) for 0, past what Windows converts, or past the year 9999.
fn rfc3339(unix: u64) -> Option<String> {
    core::rfc3339(i64::try_from(unix).ok()?)
}

// ---------- help steps (core's topic `steps`; the rest of help is made from the table) ----------

/// What the worked examples run on: a photo in a folder called Trip, taken 2024-03-08 10:15:00,
/// modified 2024-03-09 14:05:07.
struct Sample;

impl Facts for Sample {
    fn is_dir(&self) -> bool {
        false
    }
    fn size(&self) -> u64 {
        2048
    }
    fn modified(&self) -> Option<Stamp> {
        Some(Stamp { year: 2024, month: 3, day: 9, hour: 14, minute: 5, second: 7 })
    }
    fn created(&self) -> Option<Stamp> {
        Some(Stamp { year: 2024, month: 3, day: 1, hour: 9, minute: 0, second: 0 })
    }
    fn taken(&self) -> Option<Stamp> {
        Some(Stamp { year: 2024, month: 3, day: 8, hour: 10, minute: 15, second: 0 })
    }
    fn parent(&self) -> String {
        "Trip".into()
    }
}

/// A worked example: the steps as --steps takes them, run on `before` (in that order, numbered
/// from the first) by the app's own rules.
fn example(steps: &str, before: &[&str]) -> J {
    let after: Vec<J> = match parse_steps(steps).and_then(|s| compile(&s)) {
        Ok(c) => before.iter().enumerate().map(|(i, n)| J::from(rules::apply_all(&c, n, &Sample, Counter { index: i as u64, in_folder: i as u64 }).0)).collect(),
        Err((e, _)) => vec![J::from(e)],
    };
    o! { "steps": J::from_own(serde_json::from_str(steps).unwrap_or_default()), "before": strs(before), "after": J::Arr(after) }
}

fn kind(k: usize, purpose: &str, fields: &[(&'static str, &str, &str)], examples: Vec<J>) -> J {
    let defaults = serde_json::to_value(Step::new(k)).unwrap_or_default();
    let fields: Vec<J> = fields.iter().map(|(name, kind, meaning)| o! { "name": *name, "type": *kind, "default": J::from_own(defaults.get(*name).cloned().unwrap_or_default()), "meaning": *meaning }).collect();
    o! { "kind": KIND_NAMES[k], "purpose": purpose, "fields": fields, "examples": examples }
}

fn help_steps() -> J {
    let kinds = vec![
        kind(
            0,
            "Replaces text: plain (case-blind unless case) or a regular expression (Rust regex syntax, $1 and ${name} in with).",
            &[("find", "text", "What to find; empty does nothing."), ("with", "text", "What to put in its place."), ("case", "bool", "Match upper and lower case exactly."), ("regex", "bool", "find is a regular expression."), ("all", "bool", "Every match; false: the first only.")],
            vec![example(r#"[{"kind":"replace","find":"IMG_","with":"Trip "}]"#, &["IMG_0001.jpg", "IMG_0002.jpg"]), example(r#"[{"kind":"replace","find":"^(\\d{4})-(\\d{2})","with":"$2-$1","regex":true}]"#, &["2024-03 notes.txt"])],
        ),
        kind(
            1,
            "Inserts text at the start, the end or a position.",
            &[("text", "text", "What to insert."), ("at", "start|end|position", "Where."), ("pos", "number (0 to 4294967295)", "With position: 1 is before the first character (or, from_end, after the last)."), ("from_end", "bool", "Count pos from the end.")],
            vec![example(r#"[{"kind":"insert","text":" (copy)","at":"end"}]"#, &["report.docx"]), example(r#"[{"kind":"insert","text":"-","at":"position","pos":5}]"#, &["2024draft.txt"])],
        ),
        kind(
            2,
            "Removes characters: the first or last count, count from a position, text in brackets, digits, or symbols.",
            &[("mode", "first|last|range|brackets|digits|symbols", "What to remove (brackets: ( ) [ ] { } with what is inside)."), ("count", "number (0 to 4294967295)", "How many characters (first, last, range)."), ("pos", "number (0 to 4294967295)", "With range: where it starts, 1 = the first character."), ("from_end", "bool", "With range: count pos from the end.")],
            vec![example(r#"[{"kind":"remove","mode":"brackets"}]"#, &["Trip (1) [hd].mp4"]), example(r#"[{"kind":"remove","mode":"first","count":4}]"#, &["IMG_0001.jpg"])],
        ),
        kind(3, "Changes upper and lower case.", &[("mode", "lower|upper|title|sentence", "title: each word capitalised (short all-capital words like USB stay); sentence: the first letter only.")], vec![example(r#"[{"kind":"case","mode":"title"}]"#, &["my holiday PHOTO.JPG"])]),
        kind(
            4,
            "Numbers the items in list order (see --sort), counting only the items being renamed.",
            &[("start", "integer (64-bit)", "The first number."), ("step", "integer (64-bit)", "Added for each next item."), ("digits", "number (0 to 18)", "Padded with zeros to this many digits; more than 18 is refused, as in the window."), ("at", "start|end|replace", "Where the number goes; replace: the number is the whole name part."), ("sep", "text", "Between the number and the name."), ("per_folder", "bool", "Start again in each folder.")],
            vec![example(r#"[{"kind":"number","at":"start","sep":" - "}]"#, &["beach.jpg", "sunset.jpg"])],
        ),
        kind(
            5,
            "Adds a date: modified, created, or the date a photo was taken (EXIF; when a file has none, its modified date stands in and the item's note says so).",
            &[("source", "modified|created|taken", "Which date."), ("pattern", "text", "YYYY YY MM DD hh mm ss; anything else is kept as typed."), ("at", "start|end|replace", "Where it goes."), ("sep", "text", "Between the date and the name.")],
            vec![example(r#"[{"kind":"date","source":"taken","pattern":"YYYY-MM-DD"}]"#, &["IMG_0001.jpg"])],
        ),
        kind(
            6,
            "Cleans up: trims and collapses spaces, swaps spaces and separators, removes accents and characters Windows refuses.",
            &[("trim", "bool", "Spaces off both ends."), ("collapse", "bool", "Runs of spaces become one."), ("spaces", "keep|to_underscore|to_dash|to_dot|from_underscore|from_dash|from_dot", "Spaces to _ - . or those to spaces."), ("accents", "bool", "Letters without accents (é to e, ø to o, æ to ae)."), ("strip", "bool", "Remove < > : \" / \\ | ? * and control characters, and a dot or space at the end of a name.")],
            vec![example(r#"[{"kind":"cleanup"}]"#, &["  my   file  .txt"]), example(r#"[{"kind":"cleanup","spaces":"to_underscore","accents":true}]"#, &["Café crème.txt"])],
        ),
        kind(7, "Sets, lower-cases, upper-cases or removes the extension (always on the whole name; folders have none).", &[("mode", "set|lower|upper|remove", "What to do."), ("text", "text", "With set: the new extension (a leading dot is fine).")], vec![example(r#"[{"kind":"extension","mode":"lower"}]"#, &["Photo.JPG"]), example(r#"[{"kind":"extension","mode":"set","text":"jpeg"}]"#, &["Photo.jpg"])]),
        kind(
            8,
            "Builds the whole name from a template (always on the whole name).",
            &[("pattern", "text", "Fields: {name} (without extension), {ext}, {n} or {n:3} (the item's number, 1 first, padded to 0 to 18 digits), {parent} (its folder's name), {date} or {date:YYYYMMDD} (modified), {taken} or {taken:...}, {size} (bytes). {{ and }} are a brace.")],
            vec![example(r#"[{"kind":"template","pattern":"{parent} {n:3}.{ext}"}]"#, &["IMG_0001.jpg", "IMG_0002.jpg"])],
        ),
    ];
    o! {
        "format": "--steps takes a JSON array of step objects, run in order on each name. Each object has a kind and that kind's fields; a field left out takes the default listed, and a field the kind does not have, or a value past its limits, is refused. This is the form the window saves steps and presets in.",
        "common_fields": J::Arr(vec![
            o! { "name": "kind", "type": KIND_NAMES.join("|"), "default": J::Null, "meaning": "The step's kind (required)." },
            o! { "name": "enabled", "type": "bool", "default": true, "meaning": "false: the step does nothing." },
            o! { "name": "scope", "type": "name|ext|both", "default": "name", "meaning": "What the step works on: the name without its extension, the extension, or both. extension and template steps always work on the whole name." },
        ]),
        "names": "A name is split at its last dot: IMG_1.JPG is the name IMG_1 and the extension JPG; .gitignore and folders have no extension.",
        "kinds": kinds,
        "examples_note": "The examples run on a photo in a folder called Trip, taken 2024-03-08 10:15:00 and modified 2024-03-09 14:05:07; the after names are what VibeRename's rules make of the before names.",
    }
}
