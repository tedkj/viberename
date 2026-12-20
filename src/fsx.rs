//! The few file system calls VibeRename makes, straight to Windows: list a folder, look at one
//! entry, rename without ever replacing, and Explorer's own name order. Every path goes out as
//! a `\\?\` path, so long paths work and nothing is reinterpreted on the way.

use crate::rules::Stamp;
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// One directory entry as FindFirstFile reports it.
#[derive(Clone, Debug)]
pub struct Found {
    pub name: String,
    pub attrs: u32,
    pub reparse_tag: u32,
    pub size: u64,
    /// FILETIME ticks (100 ns since 1601, UTC).
    pub modified: u64,
    pub created: u64,
    /// The name on disk is not valid UTF-16 (a lone surrogate): `name` stands in for it with
    /// U+FFFD, so a path built from it points at another name (or another file).
    pub lossy: bool,
}

pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_SYSTEM: u32 = 0x4;
pub const ATTR_DIRECTORY: u32 = 0x10;
pub const ATTR_REPARSE: u32 = 0x400;
pub const ATTR_OFFLINE: u32 = 0x1000;
pub const ATTR_RECALL_ON_OPEN: u32 = 0x4_0000;
pub const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
const TAG_MOUNT_POINT: u32 = 0xA000_0003;
const TAG_SYMLINK: u32 = 0xA000_000C;

impl Found {
    pub fn is_dir(&self) -> bool {
        self.attrs & ATTR_DIRECTORY != 0
    }
    /// A symbolic link or a junction (cloud placeholders are reparse points too, but plain
    /// files and folders to the user).
    pub fn is_link(&self) -> bool {
        self.attrs & ATTR_REPARSE != 0 && matches!(self.reparse_tag, TAG_SYMLINK | TAG_MOUNT_POINT)
    }
    pub fn hidden(&self) -> bool {
        self.attrs & (ATTR_HIDDEN | ATTR_SYSTEM) != 0
    }
    /// An online-only cloud file (OneDrive and the like): reading any of its bytes makes the
    /// provider download the whole file, so it is never opened.
    pub fn online_only(&self) -> bool {
        self.attrs & (ATTR_OFFLINE | ATTR_RECALL_ON_OPEN | ATTR_RECALL_ON_DATA_ACCESS) != 0
    }
}

/// `path` as a `\\?\` path, NUL-terminated.
pub fn long(path: &Path) -> Vec<u16> {
    let s = path.as_os_str().to_string_lossy().replace('/', "\\");
    let full = if s.starts_with("\\\\?\\") {
        s
    } else if let Some(unc) = s.strip_prefix("\\\\") {
        format!("\\\\?\\UNC\\{unc}")
    } else {
        format!("\\\\?\\{s}")
    };
    full.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A folder path as the app keeps it: absolute, `..` resolved, no trailing separator (but
/// `C:\` keeps its own).
/// An absolute path without `.` or `..` parts is kept as typed: Windows' own resolving
/// (GetFullPathNameW, behind `std::path::absolute`) drops a trailing dot or space, and a folder
/// named `end.` (made by another system) would become another folder. A doubled
/// separator (`C:\a\\b`, pasted or hand-joined) is collapsed: its `\\?\` form names nothing.
pub fn normalize(path: &Path) -> PathBuf {
    let typed = path.as_os_str().to_string_lossy().replace('/', "\\");
    let plain = Path::new(&typed).is_absolute() && !typed.starts_with("\\\\?\\") && typed.split('\\').skip(1).all(|c| c != "." && c != "..");
    let abs = if plain {
        // A share's leading `\\` is its own; any other run of separators is one.
        let (lead, rest) = if let Some(r) = typed.strip_prefix("\\\\") { ("\\\\", r) } else { ("", typed.as_str()) };
        let mut s = String::from(lead);
        for (i, part) in rest.split('\\').enumerate() {
            if i > 0 && part.is_empty() {
                continue;
            }
            if i > 0 {
                s.push('\\');
            }
            s.push_str(part);
        }
        // A trailing separator (`C:\`) is kept here; the trim below decides.
        if rest.ends_with('\\') {
            s.push('\\');
        }
        PathBuf::from(s)
    } else {
        std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
    };
    let s = abs.to_string_lossy().to_string();
    let t = s.trim_end_matches(['\\', '/']);
    if t.len() == 2 && t.ends_with(':') { PathBuf::from(format!("{t}\\")) } else { PathBuf::from(t) }
}

fn found(d: &windows_sys::Win32::Storage::FileSystem::WIN32_FIND_DATAW) -> Found {
    let len = d.cFileName.iter().position(|&c| c == 0).unwrap_or(d.cFileName.len());
    let ft = |f: &windows_sys::Win32::Foundation::FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
    Found {
        name: String::from_utf16_lossy(&d.cFileName[..len]),
        attrs: d.dwFileAttributes,
        reparse_tag: if d.dwFileAttributes & ATTR_REPARSE != 0 { d.dwReserved0 } else { 0 },
        size: ((d.nFileSizeHigh as u64) << 32) | d.nFileSizeLow as u64,
        modified: ft(&d.ftLastWriteTime),
        created: ft(&d.ftCreationTime),
        lossy: String::from_utf16(&d.cFileName[..len]).is_err(),
    }
}

/// Every entry of `dir` (not `.` and `..`).
pub fn list(dir: &Path) -> std::io::Result<Vec<Found>> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, GetLastError, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, WIN32_FIND_DATAW,
    };
    let pattern = long(&dir.join("*"));
    let mut out = Vec::new();
    unsafe {
        let mut d: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileExW(pattern.as_ptr(), FindExInfoBasic, (&mut d as *mut WIN32_FIND_DATAW).cast(), FindExSearchNameMatch, std::ptr::null(), FIND_FIRST_EX_LARGE_FETCH);
        if h == INVALID_HANDLE_VALUE {
            let e = GetLastError();
            // An empty folder (a drive root with nothing in it) answers "not found".
            return if e == ERROR_FILE_NOT_FOUND && is_dir(dir) { Ok(out) } else { Err(std::io::Error::from_raw_os_error(e as i32)) };
        }
        loop {
            let f = found(&d);
            if f.name != "." && f.name != ".." {
                out.push(f);
            }
            if FindNextFileW(h, &mut d) == 0 {
                let e = GetLastError();
                FindClose(h);
                if e == ERROR_NO_MORE_FILES {
                    break;
                }
                return Err(std::io::Error::from_raw_os_error(e as i32));
            }
        }
    }
    Ok(out)
}

/// The entry at `path` itself, with its name spelled as the disk has it.
pub fn stat(path: &Path) -> std::io::Result<Found> {
    use windows_sys::Win32::Foundation::{GetLastError, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, WIN32_FIND_DATAW};
    let s = path.to_string_lossy();
    // The `?` of a leading `\\?\` (a folder typed or saved in that form) is not a wildcard.
    if s.strip_prefix("\\\\?\\").unwrap_or(&s).contains(['*', '?']) {
        return Err(std::io::Error::from_raw_os_error(123)); // a wildcard would list, not look
    }
    let p = long(path);
    unsafe {
        let mut d: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileExW(p.as_ptr(), FindExInfoBasic, (&mut d as *mut WIN32_FIND_DATAW).cast(), FindExSearchNameMatch, std::ptr::null(), 0);
        if h == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::from_raw_os_error(GetLastError() as i32));
        }
        FindClose(h);
        Ok(found(&d))
    }
}

/// The attributes of the entry at `path`, or why they cannot be had (gone, or unknown: a share
/// that does not answer, a drive not ready, access denied).
pub fn attrs(path: &Path) -> std::io::Result<u32> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};
    let a = unsafe { GetFileAttributesW(long(path).as_ptr()) };
    if a == INVALID_FILE_ATTRIBUTES {
        return Err(std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32));
    }
    Ok(a)
}

/// "Not there" (file or path not found), as opposed to "could not be asked".
pub fn is_gone(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(2) | Some(3))
}

/// A folder on a fixed local drive (`C:\...`): only such a folder is handed to the folder picker
/// as its start (a share or a removable drive that does not answer would freeze it).
/// Asks the drive type only, which reads nothing from the drive.
pub fn local_fixed(path: &Path) -> bool {
    const DRIVE_FIXED: u32 = 3;
    drive_type(path) == Some(DRIVE_FIXED)
}

/// The type of the drive a `C:\...` path is on (GetDriveTypeW, which reads nothing from the
/// drive); None for any other path.
fn drive_type(path: &Path) -> Option<u32> {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let s = path.as_os_str().to_string_lossy();
    let b = s.as_bytes();
    if b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || !matches!(b[2], b'\\' | b'/') {
        return None;
    }
    let root: Vec<u16> = format!("{}:\\", b[0] as char).encode_utf16().chain(std::iter::once(0)).collect();
    Some(unsafe { GetDriveTypeW(root.as_ptr()) })
}

/// `e`, asking about `path`, means a removable drive (a card reader, a DVD drive) with no disk
/// in it: "not ready" from a drive that can be empty. Any other "not ready" is not this.
pub fn no_media(path: &Path, e: &std::io::Error) -> bool {
    no_media_on(drive_type(path), e)
}

fn no_media_on(drive: Option<u32>, e: &std::io::Error) -> bool {
    const ERROR_NOT_READY: i32 = 21;
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_CDROM: u32 = 5;
    e.raw_os_error() == Some(ERROR_NOT_READY) && matches!(drive, Some(DRIVE_REMOVABLE | DRIVE_CDROM))
}

pub fn exists(path: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};
    unsafe { GetFileAttributesW(long(path).as_ptr()) != INVALID_FILE_ATTRIBUTES }
}

pub fn is_dir(path: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};
    let a = unsafe { GetFileAttributesW(long(path).as_ptr()) };
    a != INVALID_FILE_ATTRIBUTES && a & ATTR_DIRECTORY != 0
}

/// What folder `dir` names right now (a link on the way followed): its volume serial and 128-bit
/// file id (FILE_ID_INFO). None when the volume has no stable ids (FAT, exFAT), either is zero,
/// or it cannot be read: unknown, never "the same as" anything. Opened in its `\\?\`
/// form, as every other call here opens a path: Windows' plain-path rewriting would drop a
/// folder name's trailing dot or space and name its neighbour (`C:\t\j.` read as the junction
/// `C:\t\j`).
pub fn identity(dir: &Path) -> Option<(u64, u128)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES};
    let f = std::fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(verbatim(dir)).ok()?;
    handle_identity(&f)
}

/// `identity` of the entry at `p` itself: a link there (a junction, a symbolic link) is opened as
/// the link, never followed, so it is told from its target, as a folder's listing tells them.
pub fn own_identity(p: &Path) -> Option<(u64, u128)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES};
    let f = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(verbatim(p))
        .ok()?;
    handle_identity(&f)
}

/// `identity` of a folder or file already open (a handle the caller holds, such as a folder the
/// command line's walk holds: nothing is opened by name).
pub fn handle_identity(open: &dyn std::os::windows::io::AsRawHandle) -> Option<(u64, u128)> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW};
    const FILE_SUPPORTS_OPEN_BY_FILE_ID: u32 = 0x0100_0000;
    let h = open.as_raw_handle();
    let mut flags = 0u32;
    // SAFETY: an open handle; only the flags are asked for.
    if unsafe { GetVolumeInformationByHandleW(h, std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), &mut flags, std::ptr::null_mut(), 0) } == 0
        || flags & FILE_SUPPORTS_OPEN_BY_FILE_ID == 0
    {
        return None;
    }
    // SAFETY: a zeroed struct of the size given; the handle is open.
    let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandleEx(h, FileIdInfo, (&mut info as *mut FILE_ID_INFO).cast(), size_of::<FILE_ID_INFO>() as u32) } == 0 {
        return None;
    }
    let id = u128::from_le_bytes(info.FileId.Identifier);
    (info.VolumeSerialNumber != 0 && id != 0).then_some((info.VolumeSerialNumber, id))
}

/// `p` (absolute) in its `\\?\` form, built from its own pieces (never through a lossy string, so
/// a name that is not valid Unicode stays itself): `\\?\C:\x`, `\\?\UNC\server\share\x`; a path
/// already in a `\\?\` or `\\.\` form as it is.
pub fn verbatim(p: &Path) -> PathBuf {
    let b = p.as_os_str().as_encoded_bytes();
    if b.starts_with(br"\\?\") || b.starts_with(br"\\.\") {
        return p.to_path_buf();
    }
    let mut out = std::ffi::OsString::new();
    if b.starts_with(br"\\") {
        out.push(r"\\?\UNC\");
        // SAFETY: the two bytes cut off are ASCII backslashes, so the rest starts on a character.
        out.push(unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(&b[2..]) });
    } else {
        out.push(r"\\?\");
        out.push(p.as_os_str());
    }
    PathBuf::from(out)
}

/// The path the file system gives the folder or file `p` names now (`GetFinalPathNameByHandleW`):
/// junctions, symbolic links, mounted folders, `subst` drives, 8.3 short names, case and the
/// `\\?\` form all resolved to one spelling (`\\?\C:\...` or `\\?\UNC\...`). None when it cannot be
/// opened. What "is this inside that folder" is decided by, never the text typed.
pub fn final_path(p: &Path) -> Option<PathBuf> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES};
    let f = std::fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(verbatim(p)).ok()?;
    handle_final_path(&f)
}

/// The folder `p` names opened as the entry itself, never through a link there: its final path
/// (`final_path`) and identity (`identity`). None when it cannot be opened or is a link (a
/// junction, a symbolic link), which is never followed, so nothing on its other side is asked.
pub fn final_path_not_a_link(p: &Path) -> Option<(PathBuf, Option<(u64, u128)>)> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES};
    let f = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(verbatim(p))
        .ok()?;
    if f.metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return None;
    }
    Some((handle_final_path(&f)?, handle_identity(&f)))
}

/// How an open entry is told to be a link (`open_as_itself`): `is_link`, or a test's stand-in.
pub type LinkJudge = fn(&std::fs::File) -> std::io::Result<bool>;

/// Whether an open entry is a link: a reparse point whose tag names another place (a symbolic
/// link, a junction, a mount point). A cloud, compressed or deduplicated file is a reparse point
/// too, but it names nothing elsewhere: it is a plain file here, as the command line's guard
/// judges it.
pub fn is_link(f: &std::fs::File) -> std::io::Result<bool> {
    is_link_by(f, tag_info)
}

/// How an open entry's attributes and reparse tag are asked (`FileAttributeTagInfo`): the answer,
/// or Windows' error code. A test hands in a file system that does not know the question.
pub type TagQuery = fn(&std::fs::File) -> Result<(u32, u32), u32>;

/// Attributes and reparse tag of an open entry (`FileAttributeTagInfo`), or Windows' error code.
fn tag_info(f: &std::fs::File) -> Result<(u32, u32), u32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_TAG_INFO, FileAttributeTagInfo, GetFileInformationByHandleEx};
    let mut info = FILE_ATTRIBUTE_TAG_INFO { FileAttributes: 0, ReparseTag: 0 };
    // SAFETY: the handle stays open while `f` is borrowed; the struct is of the size given and
    // only filled by the call.
    if unsafe { GetFileInformationByHandleEx(f.as_raw_handle(), FileAttributeTagInfo, (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(), size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32) } == 0 {
        // The call's own error, read right after it.
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32);
    }
    Ok((info.FileAttributes, info.ReparseTag))
}

/// `is_link` with the tag question given. FAT32 and exFAT do not know that question (error 87;
/// some servers answer 1 or 50). Such a file system keeps no reparse points, so the entry is
/// judged from its basic attributes, as the command line's look and the settings lock judge it:
/// a reparse bit there still counts as a link, and without one it is not a link. Any other error
/// stays an error.
pub fn is_link_by(f: &std::fs::File, tag: TagQuery) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    const NAME_SURROGATE: u32 = 0x2000_0000;
    match tag(f) {
        Ok((attrs, tag)) => Ok(attrs & ATTR_REPARSE != 0 && tag & NAME_SURROGATE != 0),
        Err(code @ (1 | 50 | 87)) => crate::store_lock::attributes_untagged(f.as_raw_handle(), Some(code as i32)).map(|attrs| attrs & ATTR_REPARSE != 0).ok_or_else(std::io::Error::last_os_error),
        Err(code) => Err(std::io::Error::from_raw_os_error(code as i32)),
    }
}

/// The file at `path` opened with `access` (read-attributes access added, which shares with
/// everything) as the entry itself (FILE_FLAG_OPEN_REPARSE_POINT), never through a link there:
/// an entry `link` calls a link is closed at once and counts as not there (ERROR_FILE_NOT_FOUND),
/// so nothing it leads to is opened, and no server it names is asked. Shared every way, as std's
/// own opens are. A portable copy's window opens its own settings and journal files this way.
pub fn open_as_itself(path: &Path, access: u32, link: LinkJudge) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES};
    let f = std::fs::OpenOptions::new().access_mode(access | FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
    if link(&f)? {
        return Err(std::io::Error::from_raw_os_error(2));
    }
    Ok(f)
}

/// The file at `path` read whole, opened as itself (`open_as_itself`): a link there reads as
/// not there (NotFound).
pub fn read_as_itself(path: &Path, link: LinkJudge) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut f = open_as_itself(path, windows_sys::Win32::Foundation::GENERIC_READ, link)?;
    let mut v = Vec::new();
    f.read_to_end(&mut v)?;
    Ok(v)
}

/// `final_path` of a folder or file already open.
fn handle_final_path(f: &std::fs::File) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut buf = vec![0u16; 512];
    for _ in 0..3 {
        // SAFETY: an open handle and a buffer of the length given; flags 0: the normalised DOS name.
        let n = unsafe { GetFinalPathNameByHandleW(f.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0) } as usize;
        if n == 0 {
            return None;
        }
        if n < buf.len() {
            return Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])));
        }
        buf.resize(n + 1, 0);
    }
    None
}

/// The serial number of the volume `dir` is on now, read from the nearest folder on its way up
/// that opens (a folder gone from a drive still names that drive). Unlike `identity` it is there
/// on FAT and exFAT too: another stick or card at the same letter has another serial.
/// Three things told apart: nothing on the way up opens (the drive away), one opens
/// but its volume gives no serial (the call failed, or the serial is 0), or the serial.
pub fn volume_serial(dir: &Path) -> Volume {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, GetVolumeInformationByHandleW};
    let mut p = Some(dir);
    while let Some(d) = p {
        if let Ok(f) = std::fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(d) {
            let mut serial = 0u32;
            // SAFETY: an open handle; only the serial is asked for.
            let ok = unsafe { GetVolumeInformationByHandleW(f.as_raw_handle(), std::ptr::null_mut(), 0, &mut serial, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0) } != 0;
            return if ok && serial != 0 { Volume::Serial(serial) } else { Volume::NoSerial };
        }
        p = d.parent();
    }
    Volume::Unopened
}

/// Whether the drive a plain `X:\...` path is on keeps file ids (NTFS, ReFS; not FAT or exFAT),
/// decided from its letter alone: only a fixed or removable drive (GetDriveTypeW, which asks no
/// server) is asked, with one GetVolumeInformationW of its own root `X:\`, which is never a link.
/// No folder of the path is opened, so no link on its way is followed and no server is asked.
/// A folder typed as `\\?\X:\...` or `\\.\X:\...` is judged by its letter like `X:\...`: that
/// form names no server. None for any other path (a mapped or network drive letter, a `\\` path
/// that names a server or a device, a CD) and when the drive cannot be asked now (no disk in it).
/// Asked anew every time, nothing kept: another volume may have the letter by the next time (a
/// camera card put in where a USB disk was).
pub fn drive_keeps_ids(path: &Path) -> Option<bool> {
    drive_keeps_ids_by(path, &mut file_system_of)
}

/// `drive_keeps_ids`, with `fs_of` naming the file system on a drive's root (`X:\`, NUL-terminated).
fn drive_keeps_ids_by(path: &Path, fs_of: &mut dyn FnMut(&[u16]) -> Option<String>) -> Option<bool> {
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    let s = path.as_os_str().to_string_lossy();
    let plain = Path::new(s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix(r"\\.\")).unwrap_or(&s));
    if !matches!(drive_type(plain)?, DRIVE_REMOVABLE | DRIVE_FIXED) {
        return None;
    }
    let letter = plain.as_os_str().as_encoded_bytes()[0].to_ascii_uppercase();
    let root: Vec<u16> = format!("{}:\\", letter as char).encode_utf16().chain(std::iter::once(0)).collect();
    let fs = fs_of(&root)?;
    Some(fs.eq_ignore_ascii_case("NTFS") || fs.eq_ignore_ascii_case("ReFS"))
}

/// The name of the file system on drive root `root` (NUL-terminated), with one
/// GetVolumeInformationW; None when the drive cannot be asked now (no disk in it).
fn file_system_of(root: &[u16]) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    let mut name = [0u16; 64];
    // SAFETY: a NUL-terminated root and a buffer of the length given; only the file system's name
    // is asked for.
    let ok = unsafe { GetVolumeInformationW(root.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), name.as_mut_ptr(), name.len() as u32) } != 0;
    ok.then(|| String::from_utf16_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())]))
}

/// A path that names a server by its text (`\\server\share`, `\\?\UNC\...`, any `\\` form but a
/// drive's own `\\?\C:\...`): opening it asks that server, with the person's Windows sign-in.
pub fn names_server(p: &Path) -> bool {
    let s = p.to_string_lossy().replace('/', "\\");
    let Some(rest) = s.strip_prefix("\\\\") else { return false };
    let drive = |r: &str| matches!(r.as_bytes(), [l, b':', ..] if l.is_ascii_alphabetic());
    !rest.strip_prefix("?\\").or_else(|| rest.strip_prefix(".\\")).is_some_and(drive)
}

/// Does folder `dir` open, a link or mount point on the way followed (`volume_serial`'s test)? One
/// whose volume is away does not, though its entry may still read as a folder.
pub fn opens(dir: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES};
    std::fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir).is_ok()
}

/// What `volume_serial` found on the way up from a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Volume {
    /// Nothing on the way up opens: the drive or share is away.
    Unopened,
    /// A folder opens, but its volume gives no serial (the call failed, or the serial is 0).
    NoSerial,
    Serial(u32),
}

impl Volume {
    pub fn serial(self) -> Option<u32> {
        match self {
            Volume::Serial(s) => Some(s),
            _ => None,
        }
    }
}

/// Every entry of `dir` with its file id, which stays with the file through a rename: what
/// recovery matches files by when the journal's log lost lines (a power cut). None when the
/// volume has no stable ids (FAT and exFAT ids follow the directory entry) or `dir` cannot be read.
/// Opened in its `\\?\` form, as `identity`.
pub fn ids(dir: &Path) -> Option<Vec<(String, u128)>> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FileIdExtdDirectoryInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
    };
    const FILE_SUPPORTS_OPEN_BY_FILE_ID: u32 = 0x0100_0000;
    const ERROR_NO_MORE_FILES: i32 = 18;
    let f = std::fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(verbatim(dir)).ok()?;
    let h = f.as_raw_handle();
    let mut flags = 0u32;
    if unsafe { GetVolumeInformationByHandleW(h, std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), &mut flags, std::ptr::null_mut(), 0) } == 0
        || flags & FILE_SUPPORTS_OPEN_BY_FILE_ID == 0
    {
        return None;
    }
    let mut out = Vec::new();
    let mut buf = vec![0u64; 8192]; // 64 KB, 8-aligned
    loop {
        if unsafe { GetFileInformationByHandleEx(h, FileIdExtdDirectoryInfo, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32) } == 0 {
            return (std::io::Error::last_os_error().raw_os_error() == Some(ERROR_NO_MORE_FILES)).then_some(out);
        }
        if !id_records(&buf, &mut out) {
            return None; // a record that does not fit: not read (unknown, as a refused listing)
        }
    }
}

/// One buffer of FILE_ID_EXTD_DIR_INFO records into `out`. Every record's header and name are
/// checked to lie inside the buffer, at an 8-aligned offset, before they are read, and each next
/// record to start past this one's name: a share that hands out a bad offset or name length
/// makes it false, never a read outside the buffer (the family's, as in
/// VibeRepos `walk::parse`).
fn id_records(buf: &[u64], out: &mut Vec<(String, u128)>) -> bool {
    use windows_sys::Win32::Storage::FileSystem::FILE_ID_EXTD_DIR_INFO;
    let size = buf.len() * 8;
    let whole = std::mem::size_of::<FILE_ID_EXTD_DIR_INFO>();
    let header = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
    let base = buf.as_ptr() as *const u8;
    let mut off = 0usize;
    loop {
        if !off.is_multiple_of(8) || off + whole > size {
            return false;
        }
        // SAFETY: the whole record lies inside `buf` at an 8-aligned offset (checked above).
        let (next, id, name_bytes) = unsafe {
            let e = &*(base.add(off) as *const FILE_ID_EXTD_DIR_INFO);
            (e.NextEntryOffset as usize, u128::from_le_bytes(e.FileId.Identifier), e.FileNameLength as usize)
        };
        if off + header + name_bytes > size || (next != 0 && next < header + name_bytes) {
            return false;
        }
        // SAFETY: the name lies inside `buf` (checked above); u16 alignment holds (8-aligned
        // record, even header offset).
        let name = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(base.add(off + header) as *const u16, name_bytes / 2) });
        if name != "." && name != ".." {
            out.push((name, id));
        }
        if next == 0 {
            return true;
        }
        off += next;
    }
}

/// The name of the entry at `path` as stored (its case), or None when it is not there.
pub fn real_name(path: &Path) -> Option<String> {
    stat(path).ok().map(|f| f.name)
}

/// Not a Windows error: the journal's log could not be written, so no rename may follow.
pub const NO_JOURNAL: u32 = 0xE000_0001;
/// Not a Windows error: the by-handle mover (src/cli.rs `HandleMover`: the command line's, and the
/// window's) found something else at the item's name (another file id, size or
/// time, or a link) and left it alone.
pub const NOT_THE_ITEM: u32 = 0xE000_0002;
/// Not a Windows error: the by-handle mover could not reach the item's folder as itself from the
/// folders it holds (a link in its place), and left the item alone.
pub const FOLDER_CHANGED: u32 = 0xE000_0003;

/// Why a rename failed, in words for the result list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameError {
    pub code: u32,
}

impl RenameError {
    /// The new name is taken (the only failure the executor answers by trying another name).
    pub fn exists(&self) -> bool {
        matches!(self.code, 80 | 183)
    }

    pub fn reason(&self) -> String {
        match self.code {
            80 | 183 => "the new name is taken by another file or folder".into(),
            32 | 33 => "it is open in another program".into(),
            5 => "access denied (a folder cannot be renamed while something inside it is open)".into(),
            2 | 3 => "it is no longer there".into(),
            19 => "the disk is write-protected".into(),
            123 => "Windows refused the new name".into(),
            206 => "the name or path is too long".into(),
            NO_JOURNAL => "the journal could not be written, so the rename stopped".into(),
            NOT_THE_ITEM => "it is not the item this rename was planned for now (another file or a link has its name), so it was left as it is".into(),
            FOLDER_CHANGED => "its folder is not the folder this rename was made in now (a link or something else is in its place), so it was left as it is".into(),
            c => {
                let e = std::io::Error::from_raw_os_error(c as i32).to_string();
                // "Some message. (os error 1234)": keep the words, lower-case start, no dot.
                let words = e.split(" (os error").next().unwrap_or(&e).trim_end_matches('.').to_string();
                let mut ch = words.chars();
                match ch.next() {
                    Some(f) => f.to_lowercase().collect::<String>() + ch.as_str(),
                    None => format!("error {c}"),
                }
            }
        }
    }
}

/// Rename `from` to `to` (same folder or not), never replacing anything that is there.
pub fn rename(from: &Path, to: &Path) -> Result<(), RenameError> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let (a, b) = (long(from), long(to));
    // No MOVEFILE_REPLACE_EXISTING, no MOVEFILE_COPY_ALLOWED: a rename, or nothing.
    if unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), 0) } == 0 {
        return Err(RenameError { code: unsafe { GetLastError() } });
    }
    Ok(())
}

/// FILETIME (UTC) to the local wall clock, as Explorer shows it.
pub fn local_stamp(ft: u64) -> Option<Stamp> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    if ft == 0 {
        return None;
    }
    unsafe {
        let f = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToSystemTime(&f, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0 {
            return None;
        }
        Some(Stamp { year: local.wYear, month: local.wMonth as u8, day: local.wDay as u8, hour: local.wHour as u8, minute: local.wMinute as u8, second: local.wSecond as u8 })
    }
}

/// The current time as FILETIME ticks.
pub fn now_ft() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    since.as_nanos() as u64 / 100 + 116_444_736_000_000_000
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Explorer's order (StrCmpLogicalW: "file2" before "file10", case-blind). NUL-terminated input.
/// Not a total order (`²1.jpg < 2a.jpg < 11.jpg < ²1.jpg`): never hand it to std's sorts, which
/// may panic on such a comparator; sort by `natural_ranks` instead.
pub fn natural(a: &[u16], b: &[u16]) -> Ordering {
    use windows_sys::Win32::UI::Shell::StrCmpLogicalW;
    unsafe { StrCmpLogicalW(a.as_ptr(), b.as_ptr()) }.cmp(&0)
}

/// Each name's place in Explorer's order (names `natural` calls equal share one), so the sorts
/// that follow compare integers: a total order whatever StrCmpLogicalW says. The order comes from
/// a stable bottom-up merge sort, which takes the right run only on `Less` and never indexes from
/// a comparison, so an intransitive comparator gives some order, never a panic.
pub fn natural_ranks(names: &[&[u16]]) -> Vec<u32> {
    let n = names.len();
    let mut order: Vec<usize> = (0..n).collect();
    let mut buf = order.clone();
    let mut w = 1;
    while w < n {
        let mut i = 0;
        while i < n {
            let (mid, end) = ((i + w).min(n), (i + 2 * w).min(n));
            let (mut a, mut b, mut k) = (i, mid, i);
            while a < mid && b < end {
                if natural(names[order[b]], names[order[a]]) == Ordering::Less {
                    buf[k] = order[b];
                    b += 1;
                } else {
                    buf[k] = order[a];
                    a += 1;
                }
                k += 1;
            }
            buf[k..k + mid - a].copy_from_slice(&order[a..mid]);
            k += mid - a;
            buf[k..end].copy_from_slice(&order[b..end]);
            i = end;
        }
        std::mem::swap(&mut order, &mut buf);
        w *= 2;
    }
    let mut rank = vec![0u32; n];
    for k in 1..n {
        rank[order[k]] = rank[order[k - 1]] + (natural(names[order[k - 1]], names[order[k]]) != Ordering::Equal) as u32;
    }
    rank
}
