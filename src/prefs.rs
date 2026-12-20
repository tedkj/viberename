//! A small JSON file the app remembers things in (theme, window choices, recent entries).
//! Missing or garbled means defaults, but a garbled file is never written over: the first write
//! keeps it aside as `prefs.json.broken` (replacing an older copy, as in VibeBackup), and the
//! window says so. A file that is there but cannot be read right now is never overwritten.
//!
//! The window's changes are kept as changes, not as a merged value (the family prefs fix,
//! from VibeTrace): every write reads the file afresh and puts the unwritten changes onto
//! what it read, in order, so another instance's prefs stay, even when this window started on
//! defaults because the file could not be read then ("blind"). A change is this window's
//! delta (`Merge`: each changed field, presets one by one), so it never carries the window's
//! other fields over another instance's. The UI thread never reads the file after start:
//! `change` hands the change over and a thread writes it. Writes are whole or not at all.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// One change of this window's to the prefs, applied onto the newest prefs right before each
/// write (until it is written).
pub type Change<T> = Arc<dyn Fn(&mut T) + Send + Sync>;

/// How a window's change goes onto the file as it is now.
pub trait Merge {
    /// Onto `latest`, what changed from `before` to `own`.
    fn merge(latest: &mut Self, own: &Self, before: &Self);
}

/// The change from `before` to `own` (this window's prefs at its previous change and now): only
/// what differs goes onto the file, so it is an absolute setter, never a toggle, and re-applying
/// it onto a fresh read gives the same result.
pub fn changed<T: Merge + Send + Sync + 'static>(own: T, before: T) -> Change<T> {
    Arc::new(move |latest: &mut T| T::merge(latest, &own, &before))
}

pub struct Store<T> {
    path: PathBuf,
    /// This window's changes that are not in the file yet, oldest first.
    changes: Arc<Mutex<Vec<Change<T>>>>,
    /// This window's prefs as last loaded or written: what the changes go onto when the file is
    /// missing or garbled.
    own: Arc<Mutex<T>>,
    write: Arc<Mutex<()>>,
    /// `load` found the file garbled (told at start; the first write keeps it aside).
    broken: Arc<AtomicBool>,
    /// `load` could not read the file (it is there): nothing known of it yet.
    blind: Arc<AtomicBool>,
    /// A garbled file was kept aside and the good one not written yet.
    aside: Arc<AtomicBool>,
    /// A garbled file found after start was kept aside and replaced: told at the next change.
    kept_aside: Arc<AtomicBool>,
    /// Every write runs under the file's lock (`store_lock`): prefs.json, whose presets the
    /// command line also writes (`presets save` / `presets delete`).
    locked: bool,
    /// A write was refused by a read-only file planted at the lock's name (`Blocked::NotOurs`, one
    /// the window cannot clear; a writable one it clears itself): the changes wait in memory.
    not_ours: Arc<AtomicBool>,
    /// `not_ours` was told (once, until a write goes through again).
    not_ours_told: Arc<AtomicBool>,
    /// A portable copy whose folder cannot be written: the file is read at start, never written;
    /// the changes go onto this window's prefs in memory only.
    memory_only: bool,
    /// How a portable copy reads the file (`as_itself`): opened as itself, a link at its name read
    /// as not there, so nothing is read through a link anyone holding the stick can plant. None
    /// (an installed copy) reads it by path as 0.2.5 did: people do keep a settings file behind a
    /// symbolic link.
    links: Option<crate::fsx::LinkJudge>,
}

/// The window's words for a read-only file planted at the settings' lock name (the family's
/// sentence, as VibeBoot's "journal.json.lock is not VibeBoot's; remove it").
pub const NOT_OURS: &str = "prefs.json.lock is not VibeRename's; remove it, or the settings are not saved";

impl<T> Clone for Store<T> {
    fn clone(&self) -> Self {
        Store {
            path: self.path.clone(),
            changes: self.changes.clone(),
            own: self.own.clone(),
            write: self.write.clone(),
            broken: self.broken.clone(),
            blind: self.blind.clone(),
            aside: self.aside.clone(),
            kept_aside: self.kept_aside.clone(),
            locked: self.locked,
            not_ours: self.not_ours.clone(),
            not_ours_told: self.not_ours_told.clone(),
            memory_only: self.memory_only,
            links: self.links,
        }
    }
}

/// A lock that a panic elsewhere does not turn into a second one (the test rigs flush in Drop,
/// also while a failed test unwinds).
fn lock<X>(m: &Mutex<X>) -> MutexGuard<'_, X> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where a garbled file is kept: `prefs.json.broken`.
pub fn broken_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".broken");
    path.with_file_name(name)
}

/// Defaults when the file is missing or garbled; an error when it is there but unreadable now.
pub fn read<T: DeserializeOwned + Default>(path: &Path) -> std::io::Result<T> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(serde_json::from_str(&t).unwrap_or_default()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.kind() == std::io::ErrorKind::InvalidData => Ok(T::default()),
        Err(e) => Err(e),
    }
}

/// Whole or not at all: a crash or a power cut mid-write leaves the old file. The temp file sits
/// beside the target and is this process's own (named by its id, and made create-new), so
/// neither a second instance writing at the same moment nor a file of the user's that happens to
/// have its name is ever written into or removed: a name already taken moves on to the next.
/// It is on the disk (`sync_all`, FlushFileBuffers) before it takes the name, so a power cut
/// right after cannot leave the name on zeros, and it is removed on every error. std's
/// rename replaces with POSIX semantics on NTFS: a reader holding the file open (another
/// instance, a scanner) does not block it, where MoveFileExW is refused. The new file takes the
/// folder's attributes and ACL, as before.
pub fn write_atomic(path: &Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let pid = std::process::id();
    let mut n = 0;
    let (tmp, mut file) = loop {
        let tmp = path.with_extension(if n == 0 { format!("{pid}.tmp") } else { format!("{pid}-{n}.tmp") });
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 20 => n += 1,
            Err(e) => return Err(e),
        }
    };
    let r = file.write_all(body).and_then(|_| file.sync_all());
    drop(file);
    let r = r.and_then(|_| std::fs::rename(&tmp, path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

impl<T: Serialize + DeserializeOwned + Default + Clone + Send + 'static> Store<T> {
    pub fn new(path: PathBuf) -> Store<T> {
        Store {
            path,
            changes: Default::default(),
            own: Default::default(),
            write: Default::default(),
            broken: Default::default(),
            blind: Default::default(),
            aside: Default::default(),
            kept_aside: Default::default(),
            locked: false,
            not_ours: Default::default(),
            not_ours_told: Default::default(),
            memory_only: false,
            links: None,
        }
    }

    /// This store reading its file as itself (a portable copy's window): a link at its name is
    /// never followed and reads as no file, so the settings start as defaults.
    pub fn as_itself(mut self) -> Store<T> {
        self.links = Some(crate::fsx::is_link);
        self
    }

    /// Whether this store reads its file as itself (`as_itself`).
    pub fn reads_as_itself(&self) -> bool {
        self.links.is_some()
    }

    /// The file read whole: by its path as 0.2.5 did, or as itself (`as_itself`).
    fn read_file(&self) -> std::io::Result<Vec<u8>> {
        match self.links {
            None => std::fs::read(&self.path),
            Some(link) => crate::fsx::read_as_itself(&self.path, link),
        }
    }

    /// A store that reads the saved prefs and never writes (a portable copy on a stick that cannot
    /// be written): the window works on, and its changes last until it closes.
    pub fn memory_only(path: PathBuf) -> Store<T> {
        Store { memory_only: true, ..Store::new(path) }
    }

    /// A store that reads nothing and never writes: defaults at start, changes kept until the
    /// window closes (a portable copy whose settings folder leads elsewhere through a link, which
    /// is never followed, not even to read).
    pub fn blank() -> Store<T> {
        Store::memory_only(PathBuf::new())
    }

    pub fn is_memory_only(&self) -> bool {
        self.memory_only
    }

    /// This store's writes take the file's lock (`store_lock::for_window`): a file the command
    /// line writes too. Held by it for the whole wait: nothing is written and the changes wait for
    /// the next write (as for a file that cannot be read right now); where no lock can be made
    /// (a folder the guard refuses), the file is written as before.
    pub fn locked(mut self) -> Store<T> {
        self.locked = true;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The prefs at start: defaults when missing, garbled (noted, `broken`) or unreadable now
    /// (noted, `blind`). Reads only; a `blank` store reads nothing.
    pub fn load(&self) -> T {
        let r = if self.path.as_os_str().is_empty() { Err(std::io::ErrorKind::NotFound.into()) } else { self.read_file() };
        self.blind.store(matches!(&r, Err(e) if e.kind() != std::io::ErrorKind::NotFound), Ordering::Relaxed);
        let v = match r {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|_| {
                self.broken.store(true, Ordering::Relaxed);
                T::default()
            }),
            Err(_) => T::default(),
        };
        *lock(&self.own) = v.clone();
        v
    }

    /// `load` found the file garbled (the window tells the user).
    pub fn broken(&self) -> bool {
        self.broken.load(Ordering::Relaxed)
    }

    /// `load` could not read the file, and no write has read it since.
    pub fn blind(&self) -> bool {
        self.blind.load(Ordering::Relaxed)
    }

    /// Whether a garbled file found after start was kept aside and this window's prefs written in
    /// its place since this was last asked: the window tells the user once.
    pub fn take_kept_aside(&self) -> bool {
        self.kept_aside.swap(false, Ordering::Relaxed)
    }

    /// Whether a write was refused by a read-only file planted at the lock's name (`NOT_OURS`)
    /// and the window has not said so yet: true once, until a write goes through again.
    pub fn take_not_ours(&self) -> bool {
        self.not_ours.load(Ordering::Relaxed) && !self.not_ours_told.swap(true, Ordering::Relaxed)
    }

    /// One change of this window's: kept until it is in the file. Nothing is read here (the UI
    /// thread calls it): a thread writes it (`flush`; exit flushes the last one).
    pub fn change(&self, f: Change<T>) {
        lock(&self.changes).push(f);
        let me = self.clone();
        std::thread::spawn(move || me.flush());
    }

    /// Write the unwritten changes: read the file afresh, put every change onto it in order,
    /// write the result, and only then forget them. While the file cannot be read nothing is
    /// written and the changes wait for the next write (one still waiting at exit is lost: never
    /// this window's defaults over a file it could not read). A garbled file is kept aside first
    /// (never written over), and a garbled or missing one is replaced by this window's own prefs
    /// with the changes.
    pub fn flush(&self) {
        self.flush_within(crate::store_lock::WINDOW_WAIT);
    }

    /// The exit's flush: the lock waited for at most `store_lock::EXIT_WAIT` (300 ms), so a
    /// command line holding it cannot eat the exit's time.
    pub fn flush_at_exit(&self) {
        self.flush_within(crate::store_lock::EXIT_WAIT);
    }

    fn flush_within(&self, wait: std::time::Duration) {
        let _w = lock(&self.write);
        let n = lock(&self.changes).len();
        if n == 0 {
            return;
        }
        if self.memory_only {
            let todo: Vec<Change<T>> = lock(&self.changes).drain(..n).collect();
            let mut own = lock(&self.own);
            for f in &todo {
                f(&mut own);
            }
            return;
        }
        // A fresh portable copy has no `VibeRename-data` yet, and the lock is made only in a
        // folder whose parent is there: that one folder is made first (in a profile it is there).
        if self.locked
            && let Some(up) = self.path.parent().and_then(Path::parent)
        {
            let _ = std::fs::create_dir(up);
        }
        // A writable file planted at the lock's name is cleared by `for_window` itself.
        let _held = if self.locked {
            match crate::store_lock::for_window_within(&self.path, wait) {
                Ok(h) => h,
                // Held by the command line for the whole wait: nothing written, the changes wait
                // and go with the next write (the next change, or the exit).
                Err(crate::store_lock::Blocked::Busy) => return,
                // A read-only file planted there: never written until it is gone; the changes
                // wait in memory and the window says so once (`take_not_ours`).
                Err(crate::store_lock::Blocked::NotOurs) => {
                    self.not_ours.store(true, Ordering::Relaxed);
                    return;
                }
            }
        } else {
            None
        };
        // A link at the name (`as_itself`) is no file: this window's prefs take its name, the
        // link itself replaced, never what it leads to.
        let base = match self.read_file() {
            Ok(b) => match serde_json::from_slice::<T>(&b) {
                Ok(v) => {
                    // Mended since start: a later garbling is news again.
                    self.broken.store(false, Ordering::Relaxed);
                    Some(v)
                }
                // Garbled: kept aside (replacing an older copy), never written over.
                Err(_) if std::fs::rename(&self.path, broken_path(&self.path)).is_ok() => {
                    self.aside.store(true, Ordering::Relaxed);                    Some(lock(&self.own).clone())
                }
                Err(_) => None,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(lock(&self.own).clone()),
            // There but unreadable now (locked, denied, a share's hiccup): never written.
            Err(_) => None,
        };
        let Some(mut v) = base else { return };
        self.blind.store(false, Ordering::Relaxed);
        let todo: Vec<Change<T>> = lock(&self.changes)[..n].to_vec();
        for f in &todo {
            f(&mut v);
        }
        let ok = serde_json::to_vec_pretty(&v).map(|b| write_atomic(&self.path, &b).is_ok()).unwrap_or(false);
        if ok {
            lock(&self.changes).drain(..n);
            *lock(&self.own) = v;
            self.not_ours.store(false, Ordering::Relaxed);
            self.not_ours_told.store(false, Ordering::Relaxed);
            // Kept aside and replaced: now it is true to say so. Start already said so for the
            // file garbled then.
            if self.aside.swap(false, Ordering::Relaxed) && !self.broken.swap(false, Ordering::Relaxed) {
                self.kept_aside.store(true, Ordering::Relaxed);
            }
        }
    }
}
