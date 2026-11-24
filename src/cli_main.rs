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
    let mut paths = viberename::host::paths();
    // Live checks keep the app's settings, journal and plans in a folder of their own, as the
    // window's exe does (dev-hooks builds only).
    #[cfg(feature = "dev-hooks")]
    if let Some(home) = std::env::var_os("VIBERENAME_DEV_HOME").map(std::path::PathBuf::from) {
        paths.config = home.join("config");
        paths.local_data = home.join("local");
    }
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let code = {
        let mut out = std::io::stdout().lock();
        let mut env = viberename::cli::Env { config: paths.config, local_data: paths.local_data, mover: &mut viberename::apply::Disk, out: &mut out };
        viberename::cli::run(&args, &mut env)
    };
    std::process::exit(code);
}
