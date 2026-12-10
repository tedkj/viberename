// VibeRename-cli.exe: VibeRename's command line, for scripts and AI agents (src/cli.rs). A console
// program (no `windows_subsystem` here), so a shell waits for it and captures what it prints; it
// never makes a window. Installed beside VibeRename.exe.

fn main() {
    // DLL hardening, first of all, as in the window's exe: every DLL loaded from
    // here on comes from System32, never from the exe's own folder. The static imports are
    // covered by the link flag /DEPENDENTLOADFLAG:0x800 (build.rs). tests/pe.rs checks this block
    // comes first.
    // SAFETY: a process-wide setting with a valid flag; nothing has been loaded by name yet.
    unsafe {
        use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    // No Windows "No Disk" box: a file call on an empty card reader gets
    // its error back; and no "has stopped working" box either: a script waiting
    // on this exe gets an exit code, never a dialog nobody sees. tests/pe.rs checks this block
    // comes next.
    // SAFETY: a process-wide setting with valid flags, the bits already set kept.
    unsafe {
        use windows_sys::Win32::System::Diagnostics::Debug::{GetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode};
        SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    }
    // The app's own folders, as the window takes them: the profile's, or a portable copy's beside
    // the exe (a `portable` file there, or a removable disk, decided from the exe's final path
    // without writing a probe file, which the window's check does).
    let exe = viberename::portable::final_path(&std::env::current_exe().unwrap_or_default());
    // Named without Windows checking the folders (that check would open a profile kept on a
    // server); src/cli.rs judges their text before anything opens them.
    let installed = viberename::host::paths_unverified();
    let beside = exe.parent().map(viberename::portable::paths);
    // The other place the window's folders could be is the app's own too (`also`).
    #[allow(unused_mut)]
    let (mut paths, mut portable, mut also) = match viberename::portable::portable_dir(&exe) {
        Some(d) => (viberename::portable::paths(&d), Some(d), vec![installed.config, installed.local_data]),
        None => (installed, None, beside.map(|b| vec![b.config, b.local_data]).unwrap_or_default()),
    };
    // Live checks keep the app's settings, journal and plans in a folder of their own, as the
    // window's exe does (dev-hooks builds only). It wins over portable.
    #[cfg(feature = "dev-hooks")]
    if let Some(home) = std::env::var_os("VIBERENAME_DEV_HOME").map(std::path::PathBuf::from) {
        paths.config = home.join("config");
        paths.local_data = home.join("local");
        portable = None;
        also = Vec::new();
    }
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let code = {
        // The servers a share path may name: the app's remembered places and the servers with a
        // drive letter mapped to them (the vibeware-cli library's `cli_guard`, read only when a
        // share path is checked).
        let places = viberename::cli::SavedPlaces::new(paths.config.clone(), paths.local_data.clone());
        let mut env = viberename::cli::Env {
            config: paths.config,
            local_data: paths.local_data,
            portable,
            also,
            hook: &mut viberename::cli::NoHook,
            places: &places,
            probe: &viberename::cli_guard::probe,
            // `start apply`: this exe started again, detached (the vibeware-cli library's `cli_runs`).
            spawn: &viberename::cli_runs::spawn_detached,
            alive: &viberename::cli_runs::process_alive,
            halt: &|code| std::process::exit(code),
        };
        // The panic hook first, then the one document on stdout (the vibeware-cli library's
        // `cli_core`).
        viberename::cli::run(&args, &mut env)
    };
    std::process::exit(code);
}
