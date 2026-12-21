//! The order a batch of renames runs in. Pure: what should become what, in, the steps out.
//!
//! - Renames never move anything to another folder, so each folder is planned on its own, and
//!   folders are done deepest first: a folder's children are renamed while the folder still has
//!   the name their paths were planned with.
//! - Inside a folder, a rename whose new name is the current name of another item of the batch
//!   (a -> b while b -> c, a swap, a cycle) goes through a temporary name (`<name>.viberename-<n>`),
//!   the rest go straight. A case-only rename (`a.txt` -> `A.txt`) is direct: NTFS allows it.
//! - The executor runs a folder in three phases: into temporary names, the direct renames, out of
//!   the temporary names. See `apply`.

use crate::names::{MAX_NAME, fold};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// One rename: in folder `dir`, `from` becomes `to`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Move {
    pub dir: PathBuf,
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Index into the moves the plan was made from.
    pub id: usize,
    pub from: String,
    pub to: String,
    /// Set when the new name is held by another item of the batch until that one moves.
    pub temp: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub dir: PathBuf,
    pub items: Vec<Item>,
}

/// Groups in the order they run: deepest folder first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub groups: Vec<Group>,
}

impl Plan {
    pub fn len(&self) -> usize {
        self.groups.iter().map(|g| g.items.len()).sum()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub fn key(p: &Path) -> String {
    fold(p.to_string_lossy().trim_end_matches('\\'))
}

fn depth(p: &Path) -> usize {
    p.components().count()
}

/// The temporary name for `from`: `<from>.viberename-<n>`, or `viberename-<n>.tmp` when that would
/// be longer than a name may be, with `n` the first that is free in the folder.
pub fn temp_name(from: &str, taken: &HashSet<String>, start: u32) -> String {
    let mut n = start.max(1);
    loop {
        let long = format!("{from}.viberename-{n}");
        let t = if long.encode_utf16().count() <= MAX_NAME { long } else { format!("viberename-{n}.tmp") };
        if !taken.contains(&fold(&t)) {
            return t;
        }
        n += 1;
    }
}

/// Is `t` a temporary name `temp_name` makes of `from`: `<from>.viberename-<n>`, or one made of such
/// a name again (a recovery that parks an item still in its temporary name)?
pub fn is_temp_name(t: &str, from: &str) -> bool {
    let Some(mut parts) = t.strip_prefix(from).map(|r| r.split(".viberename-")) else { return false };
    parts.next() == Some("") && t.len() > from.len() && parts.all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

/// Plan `moves`. `existing`: the names in each folder now (by `key(dir)`), so temporary names
/// avoid them. Moves that change nothing are left out. Two moves of one item, or two moves to
/// one name, are refused: the preview must not let them through.
pub fn plan(moves: &[Move], existing: &HashMap<String, Vec<String>>) -> Result<Plan, String> {
    let mut by_dir: HashMap<String, Vec<usize>> = HashMap::new();
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    for (i, m) in moves.iter().enumerate() {
        if m.from == m.to {
            continue;
        }
        let k = key(&m.dir);
        if !by_dir.contains_key(&k) {
            dirs.push((k.clone(), m.dir.clone()));
        }
        by_dir.entry(k).or_default().push(i);
    }
    dirs.sort_by(|a, b| depth(&b.1).cmp(&depth(&a.1)).then_with(|| a.0.cmp(&b.0)));

    let mut groups = Vec::new();
    for (k, dir) in dirs {
        let ids = &by_dir[&k];
        let mut froms: HashMap<String, usize> = HashMap::new();
        let mut tos: HashSet<String> = HashSet::new();
        for &i in ids {
            if froms.insert(fold(&moves[i].from), i).is_some() {
                return Err(format!("{} is renamed twice", moves[i].from));
            }
            if !tos.insert(fold(&moves[i].to)) {
                return Err(format!("Two items would be named {}", moves[i].to));
            }
        }
        let mut taken: HashSet<String> = existing.get(&k).map(|v| v.iter().map(|n| fold(n)).collect()).unwrap_or_default();
        taken.extend(froms.keys().cloned());
        taken.extend(tos.iter().cloned());
        let mut items = Vec::with_capacity(ids.len());
        for &i in ids {
            let m = &moves[i];
            let blocked = froms.get(&fold(&m.to)).is_some_and(|&j| j != i);
            let temp = blocked.then(|| {
                let t = temp_name(&m.from, &taken, 1);
                taken.insert(fold(&t));
                t
            });
            items.push(Item { id: i, from: m.from.clone(), to: m.to.clone(), temp });
        }
        groups.push(Group { dir, items });
    }
    Ok(Plan { groups })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Into the temporary name.
    Park,
    /// Straight to the new name.
    Direct,
    /// Out of the temporary name to the new one.
    Unpark,
}

/// The renames in the order they run when nothing fails: (group, item, phase, from, to).
pub fn ops(plan: &Plan) -> Vec<(usize, usize, Phase, String, String)> {
    let mut out = Vec::new();
    for (g, group) in plan.groups.iter().enumerate() {
        for (i, it) in group.items.iter().enumerate() {
            if let Some(t) = &it.temp {
                out.push((g, i, Phase::Park, it.from.clone(), t.clone()));
            }
        }
        for (i, it) in group.items.iter().enumerate() {
            if it.temp.is_none() {
                out.push((g, i, Phase::Direct, it.from.clone(), it.to.clone()));
            }
        }
        for (i, it) in group.items.iter().enumerate() {
            if let Some(t) = &it.temp {
                out.push((g, i, Phase::Unpark, t.clone(), it.to.clone()));
            }
        }
    }
    out
}

/// Renamed folders by their old path (case-blind): where a path inside one of them is now.
#[derive(Default)]
pub struct Remap {
    moved: HashMap<String, (usize, PathBuf)>,
}

impl Remap {
    pub fn new(moved: &[(PathBuf, PathBuf)]) -> Remap {
        let mut r = Remap::default();
        for (old, new) in moved {
            r.add(old, new.clone());
        }
        r
    }

    fn add(&mut self, old: &Path, new: PathBuf) {
        self.moved.insert(key(old), (old.components().count(), new));
    }

    /// The deepest renamed folder that `dir` is in (or is) decides; whole components only.
    pub fn map(&self, dir: &Path) -> PathBuf {
        if self.moved.is_empty() {
            return dir.to_path_buf();
        }
        let d = key(dir);
        let mut end = d.len();
        loop {
            if let Some((n, new)) = self.moved.get(&d[..end]) {
                let rest: PathBuf = dir.components().skip(*n).collect();
                return if rest.as_os_str().is_empty() { new.clone() } else { new.join(rest) };
            }
            match d[..end].rfind('\\') {
                Some(i) => end = i,
                None => return dir.to_path_buf(),
            }
        }
    }
}

/// Where `dir` is now, given folders that were renamed: (full path before, full path now).
pub fn remap(dir: &Path, moved: &[(PathBuf, PathBuf)]) -> PathBuf {
    Remap::new(moved).map(dir)
}

/// Folder renames (dir, name before, name now) to (full path before, full path now), parents
/// first so a folder inside a renamed folder lands under the parent's new path.
pub fn folder_moves(folders: &[(PathBuf, String, String)]) -> Vec<(PathBuf, PathBuf)> {
    let mut f: Vec<&(PathBuf, String, String)> = folders.iter().collect();
    f.sort_by_key(|x| depth(&x.0));
    let mut out: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(f.len());
    let mut r = Remap::default();
    for (dir, before, now) in f {
        let old = dir.join(before);
        let new = r.map(dir).join(now);
        r.add(&old, new.clone());
        out.push((old, new));
    }
    out
}
