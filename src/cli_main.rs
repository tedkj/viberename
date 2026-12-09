// VibeRename-cli.exe: VibeRename's command line, for scripts and AI agents (src/cli.rs). A console
// program (no `windows_subsystem` here), so a shell waits for it and captures what it prints; it
// never makes a window. Installed beside VibeRename.exe.

fn main() {
    // DLL hardening, first of all, as in the window's exe (VibeLink LINK-1): every DLL loaded from
    // here on comes from System32, never from the exe's own folder. The static imports are
    // covered by the link flag /DEPENDENTLOADFLAG:0x800 (build.rs). tests/pe.rs checks this block
    // comes first.
    // SAFETY: a process-wide setting with a valid flag; nothing has been loaded by name yet.
    unsafe {
        use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    // No Windows "No Disk" box (review fix-popup, RX1): a file call on an empty card reader gets
    // its error back; and no "has stopped working" box either (CLI round 3, A2): a script waiting
    // on this exe gets an exit code, never a dialog nobody sees. tests/pe.rs checks this block
    // comes next.
    // SAFETY: a process-wide setting with valid flags, the bits already set kept.
    unsafe {
        use windows_sys::Win32::System::Diagnostics::Debug::{GetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode};
        SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    }
    #[allow(unused_mut)]
    // Named without Windows checking the folders (that check would open a profile kept on a
    // server); src/cli.rs judges their text before anything opens them.
    let mut paths = viberename::host::paths_unverified();
    // Live checks keep the app's settings, journal and plans in a folder of their own, as the
    // window's exe does (dev-hooks builds only).
    #[cfg(feature = "dev-hooks")]
    if let Some(home) = std::env::var_os("VIBERENAME_DEV_HOME").map(std::path::PathBuf::from) {
        paths.config = home.join("config");
        paths.local_data = home.join("local");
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
