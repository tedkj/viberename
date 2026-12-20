//! VibeRename: Renames many files at once, with a live preview before and an undo after, safe even through a crash. A VibeWare app: Rust and Slint on the software renderer,
//! one small exe, no runtime beside it.

pub mod apply;
pub mod check;
pub mod cli;
// The command line's shared plumbing is the vibeware-cli library, the same for every
// VibeWare app; the module names are the ones these files had here.
pub use vibeware_cli::{cli_core, cli_guard, cli_runs};
pub mod controller;
pub mod exif;
pub mod fsx;
pub mod host;
pub mod names;
pub mod plan;
pub mod portable;
pub mod prefs;
pub mod preview;
pub mod rules;
pub mod scan;
pub mod store_lock;
pub mod text;
pub mod trust;

use serde::{Deserialize, Serialize};
use slint::ComponentHandle;

slint::include_modules!();

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Steps saved under a name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    pub steps: Vec<rules::Step>,
}

/// What the window remembers between runs (prefs.json in %APPDATA%\com.tedkj.viberename).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// "dark" or "light" once the user has picked one; until then the system's choice.
    pub theme: Option<String>,
    /// The last folder loaded (opened again on start).
    pub folder: Option<String>,
    pub subfolders: bool,
    pub what: scan::What,
    pub filter: String,
    pub sort: scan::SortKey,
    pub descending: bool,
    pub show_hidden: bool,
    /// The steps of the last session.
    pub steps: Vec<rules::Step>,
    pub presets: Vec<Preset>,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            theme: None,
            folder: None,
            subfolders: false,
            what: scan::What::Files,
            filter: String::new(),
            sort: scan::SortKey::Name,
            descending: false,
            show_hidden: false,
            // A first start shows how it works: one Replace step, waiting for its text.
            steps: vec![rules::Step::new(0)],
            presets: Vec::new(),
        }
    }
}

/// Onto `latest`, what this window changed from `before` to `own`: each changed field, and
/// presets one by one (by name: added, replaced, deleted), so another instance's stay.
impl prefs::Merge for Prefs {
    fn merge(latest: &mut Prefs, own: &Prefs, before: &Prefs) {
        use names::fold;
        let Prefs { theme, folder, subfolders, what, filter, sort, descending, show_hidden, steps, presets } = own;
        macro_rules! take {
            ($($f:ident),*) => {$(
                if *$f != before.$f {
                    latest.$f = $f.clone();
                }
            )*};
        }
        take!(theme, folder, subfolders, what, filter, sort, descending, show_hidden, steps);
        for gone in before.presets.iter().filter(|b| !presets.iter().any(|o| fold(&o.name) == fold(&b.name))) {
            latest.presets.retain(|l| fold(&l.name) != fold(&gone.name));
        }
        for (i, p) in presets.iter().enumerate().filter(|(_, o)| !before.presets.contains(o)) {
            let find = |name: &str| latest.presets.iter().position(|l| fold(&l.name) == fold(name));
            match find(&p.name) {
                Some(k) => latest.presets[k] = p.clone(),
                // Added: right after the preset it follows in this window, else right before the
                // one it precedes, else last. So Delete preset's Undo puts it back in its place
                // in prefs.json too, and another window's presets keep theirs.
                None => {
                    let after = presets[..i].iter().rev().find_map(|o| find(&o.name)).map(|k| k + 1);
                    let at = after.or_else(|| presets[i + 1..].iter().find_map(|o| find(&o.name))).unwrap_or(latest.presets.len());
                    latest.presets.insert(at, p.clone());
                }
            }
        }
    }
}

impl Prefs {
    pub fn dark(&self) -> bool {
        match self.theme.as_deref() {
            Some("dark") => true,
            Some("light") => false,
            _ => host::system_dark(),
        }
    }
}

/// The window's settings store for a copy in `mode` whose settings folder is `config`. Locked: the
/// command line writes presets into the same file (`presets save` / `delete`). A portable copy
/// whose folder cannot be written reads its saved settings and writes nothing; one whose
/// `VibeRename-data`, its `config` or `local`, or `local\journal`, is a link reads nothing either, so nothing
/// is opened through the link. Every other portable copy reads prefs.json as itself: a link there
/// is never followed and the settings start as defaults. An installed copy reads it by path, as
/// 0.2.5 did.
pub fn window_store(mode: &portable::Mode, config: &std::path::Path) -> prefs::Store<Prefs> {
    match mode {
        portable::Mode::ReadOnly { dir } if portable::data_root_is_link(dir) => prefs::Store::blank(),
        portable::Mode::ReadOnly { .. } => prefs::Store::memory_only(config.join("prefs.json")).as_itself(),
        portable::Mode::Portable { .. } => prefs::Store::new(config.join("prefs.json")).locked().as_itself(),
        portable::Mode::Installed => prefs::Store::new(config.join("prefs.json")).locked(),
    }
}

/// The window with its basics wired: theme, About, copying. The controller adds the rest (the
/// theme toggle and its saving among them).
pub fn window(prefs: prefs::Store<Prefs>) -> Result<AppWindow, slint::PlatformError> {
    let ui = AppWindow::new()?;
    let p = prefs.load();
    ui.global::<Theme>().set_dark(p.dark());
    ui.set_version(VERSION.into());
    ui.on_copy_text(|t| host::copy_text(&t).is_ok());
    Ok(ui)
}
