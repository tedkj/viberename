//! The date a photo was taken: EXIF DateTimeOriginal (tag 0x9003) from a JPEG's APP1 segment or
//! a TIFF file (and the TIFF-based raw formats: DNG, NEF, CR2, ARW, ORF, RW2, ...). A small
//! reader of our own: every offset is checked, nothing is trusted, and anything odd is "no date".

use crate::rules::Stamp;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Bytes from somewhere at an offset (a slice in the tests, a file in the app).
pub trait Source {
    fn read_at(&mut self, offset: u64, len: usize) -> Option<Vec<u8>>;
}

impl Source for &[u8] {
    fn read_at(&mut self, offset: u64, len: usize) -> Option<Vec<u8>> {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(len)?;
        self.get(start..end).map(|s| s.to_vec())
    }
}

struct FileSource(std::fs::File);

impl Source for FileSource {
    fn read_at(&mut self, offset: u64, len: usize) -> Option<Vec<u8>> {
        self.0.seek(SeekFrom::Start(offset)).ok()?;
        let mut buf = vec![0; len];
        self.0.read_exact(&mut buf).ok()?;
        Some(buf)
    }
}

/// Extensions worth opening for a date taken.
pub fn may_have_date(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "jpe" | "jfif" | "tif" | "tiff" | "dng" | "nef" | "nrw" | "cr2" | "arw" | "sr2" | "srf" | "srw" | "orf" | "pef" | "rw2" | "3fr" | "erf" | "kdc" | "mef" | "mos" | "iiq"
    )
}

/// The date taken of the file at `path`, if it has one. Opened in its `\\?\` form (as every path
/// of the engine is, `fsx::long`): Windows' plain-path rewriting would drop a folder name's
/// trailing dot or space and open a neighbour's file (audit A-Rename-3).
pub fn read_taken(path: &Path) -> Option<Stamp> {
    let f = std::fs::File::open(crate::fsx::verbatim(path)).ok()?;
    read_taken_from(f)
}

/// The date taken of a file already opened (the command line opens it through its path guard,
/// as itself, never following a link: src/cli.rs).
pub fn read_taken_from(f: std::fs::File) -> Option<Stamp> {
    taken(&mut FileSource(f))
}

/// The date taken from a JPEG or TIFF byte stream.
pub fn taken(src: &mut dyn Source) -> Option<Stamp> {
    let head = src.read_at(0, 4)?;
    if head[0] == 0xFF && head[1] == 0xD8 {
        let (start, len) = jpeg_exif(src)?;
        let mut sub = Window { src, start, len };
        tiff(&mut sub)
    } else {
        let mut sub = Window { src, start: 0, len: u64::MAX };
        tiff(&mut sub)
    }
}

/// A part of a source (the TIFF block inside a JPEG): offsets inside it start at 0.
struct Window<'a> {
    src: &'a mut dyn Source,
    start: u64,
    len: u64,
}

impl Source for Window<'_> {
    fn read_at(&mut self, offset: u64, len: usize) -> Option<Vec<u8>> {
        if offset.checked_add(len as u64)? > self.len {
            return None;
        }
        self.src.read_at(self.start.checked_add(offset)?, len)
    }
}

/// Where the TIFF block of the first `Exif\0\0` APP1 segment is: (offset, length).
fn jpeg_exif(src: &mut dyn Source) -> Option<(u64, u64)> {
    let mut pos: u64 = 2;
    for _ in 0..64 {
        let m = src.read_at(pos, 2)?;
        if m[0] != 0xFF {
            return None;
        }
        let marker = m[1];
        if marker == 0xFF {
            pos += 1; // fill byte
            continue;
        }
        // Markers without a length; the image data (SOS) or the end: no EXIF from here on.
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        let l = src.read_at(pos + 2, 2)?;
        let len = u16::from_be_bytes([l[0], l[1]]) as u64;
        if len < 2 {
            return None;
        }
        if marker == 0xE1 && len >= 8 {
            let id = src.read_at(pos + 4, 6)?;
            if id == b"Exif\0\0" {
                return Some((pos + 10, len - 8));
            }
        }
        pos += 2 + len;
    }
    None
}

#[derive(Clone, Copy)]
enum Order {
    Little,
    Big,
}

fn u16_at(b: &[u8], i: usize, o: Order) -> Option<u16> {
    let s: [u8; 2] = b.get(i..i + 2)?.try_into().ok()?;
    Some(match o {
        Order::Little => u16::from_le_bytes(s),
        Order::Big => u16::from_be_bytes(s),
    })
}

fn u32_at(b: &[u8], i: usize, o: Order) -> Option<u32> {
    let s: [u8; 4] = b.get(i..i + 4)?.try_into().ok()?;
    Some(match o {
        Order::Little => u32::from_le_bytes(s),
        Order::Big => u32::from_be_bytes(s),
    })
}

const EXIF_IFD: u16 = 0x8769;
const DATE_TIME_ORIGINAL: u16 = 0x9003;
const ASCII: u16 = 2;

fn tiff(src: &mut dyn Source) -> Option<Stamp> {
    let h = src.read_at(0, 8)?;
    let o = match &h[0..2] {
        b"II" => Order::Little,
        b"MM" => Order::Big,
        _ => return None,
    };
    // 42 for TIFF; the raw formats that vary it: Panasonic 0x55, Olympus "RO"/"SR".
    let magic = u16_at(&h, 2, o)?;
    if !matches!(magic, 42 | 0x55 | 0x4F52 | 0x5352) {
        return None;
    }
    let ifd0 = u32_at(&h, 4, o)? as u64;
    let entries = ifd(src, ifd0, o)?;
    if let Some(e) = entries.iter().find(|e| e.tag == EXIF_IFD)
        && let Some(exif) = ifd(src, e.value as u64, o)
        && let Some(d) = exif.iter().find(|e| e.tag == DATE_TIME_ORIGINAL).and_then(|e| date(src, e))
    {
        return Some(d);
    }
    // Some writers put it in IFD0 itself.
    entries.iter().find(|e| e.tag == DATE_TIME_ORIGINAL).and_then(|e| date(src, e))
}

struct Entry {
    tag: u16,
    kind: u16,
    count: u32,
    /// The value itself when it fits in 4 bytes, else its offset.
    value: u32,
}

fn ifd(src: &mut dyn Source, at: u64, o: Order) -> Option<Vec<Entry>> {
    let n = u16_at(&src.read_at(at, 2)?, 0, o)? as usize;
    if n == 0 || n > 1000 {
        return None;
    }
    let b = src.read_at(at + 2, n * 12)?;
    let mut out = Vec::with_capacity(n);
    for k in 0..n {
        let i = k * 12;
        out.push(Entry { tag: u16_at(&b, i, o)?, kind: u16_at(&b, i + 2, o)?, count: u32_at(&b, i + 4, o)?, value: u32_at(&b, i + 8, o)? });
    }
    Some(out)
}

/// "YYYY:MM:DD HH:MM:SS", checked field by field; an all-zero or blank date is no date.
/// (At 19+ bytes the text never fits in the entry: `value` is its offset.)
fn date(src: &mut dyn Source, e: &Entry) -> Option<Stamp> {
    if e.kind != ASCII || e.count < 19 || e.count > 64 {
        return None;
    }
    parse(&src.read_at(e.value as u64, 19)?)
}

fn parse(b: &[u8]) -> Option<Stamp> {
    let s = std::str::from_utf8(b).ok()?;
    let num = |r: std::ops::Range<usize>| -> Option<u32> {
        let t = s.get(r)?;
        if !t.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        t.parse().ok()
    };
    if s.as_bytes()[4] != b':' || s.as_bytes()[7] != b':' || s.as_bytes()[13] != b':' || s.as_bytes()[16] != b':' {
        return None;
    }
    let (y, mo, d, h, mi, se) = (num(0..4)?, num(5..7)?, num(8..10)?, num(11..13)?, num(14..16)?, num(17..19)?);
    if y == 0 || !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    Some(Stamp { year: y as u16, month: mo as u8, day: d as u8, hour: h as u8, minute: mi as u8, second: se.min(59) as u8 })
}
