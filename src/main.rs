// VibeRename: one process, no browser engine, the software renderer.
#![windows_subsystem = "windows"]

use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use slint::{ComponentHandle, Timer};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use viberename::controller::{App, Deps};

/// The real release-list fetcher (WinHTTP), the exe's alone: it is in no test build, not the
/// lib's, not the integration tests', not this exe's own unit tests', so no test can go online
/// (tests/pe.rs checks this line).
#[cfg(not(test))]
mod net;

thread_local! {
    /// The controller, for the wake-ups posted from other threads.
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// The window's Win32 handle, for `host::fit_to_work_area`.
fn hwnd_of(w: &slint::winit_030::winit::window::Window) -> Option<isize> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match w.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

fn main() -> Result<(), slint::PlatformError> {
    // DLL hardening, first of all: every DLL loaded from here on comes from
    // System32, never from the exe's own folder (a USB stick's, which anyone holding it can write,
    // or the per-user install folder, which the user's own programs can write). The static imports
    // are covered by the link flag
    // /DEPENDENTLOADFLAG:0x800 (build.rs).
    // SAFETY: a process-wide setting with a valid flag; nothing has been loaded by name yet.
    unsafe {
        use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    // No Windows "No Disk" box: a file call on an empty card reader or drive gets its error back
    // instead of a modal box. tests/pe.rs checks this block comes next.
    // SAFETY: a process-wide setting with a valid flag, the bits already set kept.
    unsafe {
        use windows_sys::Win32::System::Diagnostics::Debug::{GetErrorMode, SEM_FAILCRITICALERRORS, SetErrorMode};
        SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS);
    }
    // The exe's identity as this process started from it, taken now, before an install could
    // replace it, and handed to every check. Right after the two blocks above, before
    // the command line, the folders, the window or anything that waits. Every start (the Start
    // menu, Explorer's Send to with files) runs this one path, with no hand-off to another
    // process, and About's check is the only install check there is.
    let started = viberename::trust::exe_identity();
    // The command line: `VibeRename.exe <folder or files...>` (also Explorer's Send to, which
    // passes full paths). VibeRename takes no option: one (`--...`) ends the process before any
    // window or file (exit code 2).
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if args.iter().any(|a| a.as_os_str().as_encoded_bytes().starts_with(b"--")) {
        std::process::exit(2);
    }
    // Portable (a `portable` file beside the exe, or a removable disk) is decided before any
    // prefs are read, from the exe's final path.
    let exe = viberename::portable::final_path(&std::env::current_exe().unwrap_or_default());
    #[allow(unused_mut)]
    let mut mode = viberename::portable::detect(&exe);
    #[allow(unused_mut)]
    let mut paths = match &mode {
        viberename::portable::Mode::Installed => viberename::host::paths(),
        viberename::portable::Mode::Portable { dir } | viberename::portable::Mode::ReadOnly { dir } => viberename::portable::paths(dir),
    };
    // Measurements and live checks keep the app's settings and journal in a folder of their own.
    // It wins over portable.
    #[cfg(feature = "dev-hooks")]
    if let Some(home) = std::env::var_os("VIBERENAME_DEV_HOME").map(PathBuf::from) {
        paths.config = home.join("config");
        paths.local_data = home.join("local");
        mode = viberename::portable::Mode::Installed;
    }
    // The probe hands back the value it was asked about, and `main` goes on with that one only: the
    // old binding is gone (`dev_probe`).
    #[cfg(feature = "dev-hooks")]
    let paths = dev_probe(paths);
    // Locked: the command line writes presets into the same file (`presets save` / `delete`).
    // A portable copy whose folder cannot be written reads its saved settings and writes nothing.
    let prefs = if matches!(mode, viberename::portable::Mode::ReadOnly { .. }) { viberename::prefs::Store::memory_only(paths.config.join("prefs.json")) } else { viberename::prefs::Store::new(paths.config.join("prefs.json")).locked() };
    let ui = viberename::window(prefs.clone())?;
    // The one place that names the real release-list fetcher (tests/pe.rs checks it): every test
    // hands the controller a fake, so no test goes online. This exe's unit-test build has no
    // `net` and never runs `main`: it gets a stand-in that fetches nothing.
    #[cfg(not(test))]
    let fetch = Arc::new(net::fetch_release_list);
    #[cfg(test)]
    let fetch = Arc::new(|_: &str| viberename::check::Fetched::Failed("a test build has no fetcher".into()));

    let picker = ui.as_weak();
    let deps = Deps {
        prefs: prefs.clone(),
        journal: paths.local_data.join("journal"),
        wake: Arc::new(|| {
            let _ = slint::invoke_from_event_loop(|| {
                APP.with(|a| {
                    let app = a.borrow().clone();
                    if let Some(app) = app {
                        app.pump();
                    }
                })
            });
        }),
        pick_folder: Box::new(move |start| {
            let ui = picker.upgrade()?;
            let dialog = ui.window().with_winit_window(|w| rfd::FileDialog::new().set_parent(w)).unwrap_or_default();
            let dialog = match start {
                Some(s) => dialog.set_directory(s),
                None => dialog,
            };
            dialog.set_title("Pick a folder to rename in").pick_folder()
        }),
        copy: Box::new(|t| viberename::host::copy_text(t).is_ok()),
        // The shell can take a moment: never on the window's thread.
        open_url: Box::new(|u| {
            let u = u.to_string();
            std::thread::spawn(move || {
                let _ = viberename::host::open_url(&u);
            });
        }),
        inspect: Arc::new(move |installed: &bool| viberename::trust::inspect_from(started, &viberename::trust::own_exe(), *installed)),
        fetch,
        release: viberename::check::Release::this(),
        exe_drive: viberename::portable::drive_of(&exe),
        mode,
    };
    let app = App::new(&ui, deps);
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));
    app.boot();

    // `VibeRename.exe <folder or files...>` (also Explorer's Send to), read at the top.
    if !args.is_empty() {
        app.open_paths(args);
    }

    // Files dragged in from Explorer: highlight while they hover, load on drop.
    let dropped: Rc<RefCell<Vec<PathBuf>>> = Rc::default();
    // The window opens at its preferred size; on a small or highly scaled screen that runs past
    // the taskbar, so the first window event once it is on screen fits it into the monitor's work
    // area, once (a minimized start waits for the restore).
    let fitted = std::cell::Cell::new(false);
    {
        let (app, weak, dropped) = (app.clone(), ui.as_weak(), dropped.clone());
        ui.window().on_winit_window_event(move |window, event| {
            if !fitted.get() && window.with_winit_window(hwnd_of).flatten().and_then(viberename::host::fit_to_work_area).is_some() {
                fitted.set(true);
            }
            match event {
                WindowEvent::HoveredFile(_) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_drop_hover(true);
                    }
                }
                WindowEvent::HoveredFileCancelled => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_drop_hover(false);
                    }
                }
                WindowEvent::DroppedFile(path) => {
                    // One event per file: collect them, act once the batch is in.
                    let first = dropped.borrow().is_empty();
                    dropped.borrow_mut().push(path.clone());
                    if first {
                        let (app, weak, dropped) = (app.clone(), weak.clone(), dropped.clone());
                        Timer::single_shot(Duration::from_millis(0), move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_drop_hover(false);
                            }
                            let files = std::mem::take(&mut *dropped.borrow_mut());
                            app.open_paths(files);
                        });
                    }
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }

    let ran = ui.run();
    APP.with(|a| *a.borrow_mut() = None);
    // A change from the last moments, still on its way to disk; the lock waited for at most
    // 300 ms (`store_lock::EXIT_WAIT`), so a command line holding it cannot eat the exit.
    prefs.flush_at_exit();
    ran
}

/// Live checks only: with VIBERENAME_DEV_PROBE set, `main` writes the
/// app's data folders, one a line on stdout, and ends (exit 0) right after the dev home, before
/// any of them is used and before any window. Else it hands back the value it was given,
/// unchanged, and `main` goes on with it (`let paths = dev_probe(paths);`), so the folders the
/// probe names are the ones `main` uses. tests/pe.rs asks this before it starts the exe for real
/// (`run_exe`): every folder must be inside the scratch dev home it gave, so an override that is
/// gone, compiled out or too late fails there, by what the exe does.
#[cfg(feature = "dev-hooks")]
fn dev_probe(paths: viberename::host::Paths) -> viberename::host::Paths {
    use std::io::Write;
    if std::env::var_os("VIBERENAME_DEV_PROBE").is_some() {
        let mut out = std::io::stdout().lock();
        for f in [&paths.config, &paths.local_data] {
            let _ = writeln!(out, "{}", f.display());
        }
        let _ = out.flush();
        std::process::exit(0);
    }
    paths
}
