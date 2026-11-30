//! Own TIFF-structure walker for camera RAW files.
//!
//! It accepts the standard TIFF magic (42) and the non-standard ones used by RAW
//! formats (Panasonic RW2 `0x55`, Olympus ORF `0x4f52`/`0x5352`), walks the IFD chain,
//! SubIFDs and the EXIF IFD with bounds checks and loop protection, and finds embedded
//! JPEG previews. Every offset is checked against the buffer; malformed structures
//! yield fewer results, never a panic.

use std::collections::HashSet;
use std::ops::Range;

use crate::jpeg;

/// Tag numbers used here.
mod tag {
    pub const IMAGE_WIDTH: u16 = 0x0100;
    pub const IMAGE_LENGTH: u16 = 0x0101;
    pub const COMPRESSION: u16 = 0x0103;
    pub const STRIP_OFFSETS: u16 = 0x0111;
    pub const STRIP_BYTE_COUNTS: u16 = 0x0117;
    pub const SUB_IFDS: u16 = 0x014a;
    pub const JPEG_IF_OFFSET: u16 = 0x0201;
    pub const JPEG_IF_LENGTH: u16 = 0x0202;
    pub const RW2_JPG_FROM_RAW: u16 = 0x002e;
    pub const EXIF_IFD: u16 = 0x8769;
    pub const XMP: u16 = 0x02bc;
}

/// Caps that keep hostile files cheap.
const MAX_IFDS: usize = 64;
const MAX_ENTRIES: usize = 2048;
const MAX_CHAIN: usize = 16;
const MAX_DEPTH: usize = 4;

/// A parsed TIFF header over an in-memory file.
#[derive(Debug, Clone, Copy)]
pub struct Tiff<'a> {
    data: &'a [u8],
    le: bool,
    magic: u16,
    ifd0: u32,
}

/// One IFD entry.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// Tag number.
    pub tag: u16,
    /// Field type.
    pub typ: u16,
    /// Value count.
    pub count: u32,
    /// Absolute offset of the 4-byte value/offset field.
    field: usize,
}

/// One image file directory.
#[derive(Debug, Clone, Default)]
pub struct Ifd {
    /// Entries in file order.
    pub entries: Vec<Entry>,
}

impl Ifd {
    /// The entry for `tag`.
    pub fn get(&self, tag: u16) -> Option<&Entry> {
        self.entries.iter().find(|e| e.tag == tag)
    }
}

fn type_size(typ: u16) -> Option<usize> {
    Some(match typ {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => return None,
    })
}

impl<'a> Tiff<'a> {
    /// Parses the 8-byte header. Accepts magic 42, 0x55 (RW2), 0x4f52 and 0x5352 (ORF).
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let le = match data.get(0..2)? {
            b"II" => true,
            b"MM" => false,
            _ => return None,
        };
        let mut t = Self {
            data,
            le,
            magic: 0,
            ifd0: 0,
        };
        t.magic = t.u16_at(2)?;
        if !matches!(t.magic, 42 | 0x55 | 0x4f52 | 0x5352) {
            return None;
        }
        t.ifd0 = t.u32_at(4)?;
        Some(t)
    }

    /// The header magic.
    pub fn magic(&self) -> u16 {
        self.magic
    }

    fn u16_at(&self, off: usize) -> Option<u16> {
        let b = self.data.get(off..off.checked_add(2)?)?;
        Some(if self.le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    }

    fn u32_at(&self, off: usize) -> Option<u32> {
        let b = self.data.get(off..off.checked_add(4)?)?;
        Some(if self.le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    }

    /// Reads the IFD at `off` and the offset of the next one.
    pub fn ifd_at(&self, off: u32) -> Option<(Ifd, u32)> {
        let off = usize::try_from(off).ok()?;
        let n = usize::from(self.u16_at(off)?);
        if n == 0 || n > MAX_ENTRIES {
            return None;
        }
        let mut entries = Vec::with_capacity(n);
        for i in 0..n {
            let at = off + 2 + 12 * i;
            let (Some(tag), Some(typ), Some(count)) =
                (self.u16_at(at), self.u16_at(at + 2), self.u32_at(at + 4))
            else {
                break;
            };
            entries.push(Entry {
                tag,
                typ,
                count,
                field: at + 8,
            });
        }
        let next = self.u32_at(off + 2 + 12 * n).unwrap_or(0);
        Some((Ifd { entries }, next))
    }

    /// The byte range of an entry's value.
    pub fn value_range(&self, e: &Entry) -> Option<Range<usize>> {
        let size = type_size(e.typ)?.checked_mul(usize::try_from(e.count).ok()?)?;
        let start = if size <= 4 {
            e.field
        } else {
            usize::try_from(self.u32_at(e.field)?).ok()?
        };
        let end = start.checked_add(size)?;
        (end <= self.data.len()).then_some(start..end)
    }

    /// The raw bytes of an entry's value.
    pub fn value_bytes(&self, e: &Entry) -> Option<&'a [u8]> {
        self.data.get(self.value_range(e)?)
    }

    /// SHORT/LONG values as `u32` (at most 4096 of them).
    pub fn values_u32(&self, e: &Entry) -> Vec<u32> {
        let Some(r) = self.value_range(e) else {
            return Vec::new();
        };
        let step = match e.typ {
            3 => 2,
            4 | 13 => 4,
            _ => return Vec::new(),
        };
        r.step_by(step)
            .take(4096)
            .filter_map(|o| {
                if step == 2 {
                    self.u16_at(o).map(u32::from)
                } else {
                    self.u32_at(o)
                }
            })
            .collect()
    }

    /// First SHORT/LONG value.
    pub fn value_u32(&self, e: &Entry) -> Option<u32> {
        self.values_u32(e).first().copied()
    }

    /// All reachable IFDs: the IFD0 chain, SubIFDs (recursively) and EXIF IFDs.
    pub fn all_ifds(&self) -> Vec<Ifd> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        self.walk_chain(self.ifd0, 0, &mut seen, &mut out);
        out
    }

    fn walk_chain(&self, start: u32, depth: usize, seen: &mut HashSet<u32>, out: &mut Vec<Ifd>) {
        let mut off = start;
        for _ in 0..MAX_CHAIN {
            if off == 0 || out.len() >= MAX_IFDS || !seen.insert(off) {
                return;
            }
            let Some((ifd, next)) = self.ifd_at(off) else {
                return;
            };
            let mut children = Vec::new();
            if depth < MAX_DEPTH {
                for t in [tag::SUB_IFDS, tag::EXIF_IFD] {
                    if let Some(e) = ifd.get(t) {
                        children.extend(self.values_u32(e));
                    }
                }
            }
            out.push(ifd);
            for c in children {
                self.walk_chain(c, depth + 1, seen, out);
            }
            off = next;
        }
    }

    /// IFD0, if readable.
    pub fn ifd0(&self) -> Option<Ifd> {
        self.ifd_at(self.ifd0).map(|(i, _)| i)
    }

    /// The XMP packet (tag 700) of IFD0.
    pub fn xmp(&self) -> Option<&'a [u8]> {
        let ifd0 = self.ifd0()?;
        self.value_bytes(ifd0.get(tag::XMP)?)
    }

    /// `ImageWidth`/`ImageLength` of IFD0.
    pub fn ifd0_dimensions(&self) -> Option<(u32, u32)> {
        let ifd0 = self.ifd0()?;
        let w = self.value_u32(ifd0.get(tag::IMAGE_WIDTH)?)?;
        let h = self.value_u32(ifd0.get(tag::IMAGE_LENGTH)?)?;
        Some((w, h))
    }

    /// Every embedded, displayable JPEG stream found in the structure.
    pub fn embedded_jpegs(&self) -> Vec<Preview> {
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for ifd in self.all_ifds() {
            if let (Some(o), Some(l)) = (ifd.get(tag::JPEG_IF_OFFSET), ifd.get(tag::JPEG_IF_LENGTH))
                && let (Some(o), Some(l)) = (self.value_u32(o), self.value_u32(l))
            {
                let start = o as usize;
                ranges.push(start..start.saturating_add(l as usize));
            }
            let compression = ifd.get(tag::COMPRESSION).and_then(|e| self.value_u32(e));
            if matches!(compression, Some(6 | 7))
                && let (Some(o), Some(l)) =
                    (ifd.get(tag::STRIP_OFFSETS), ifd.get(tag::STRIP_BYTE_COUNTS))
            {
                let (offs, lens) = (self.values_u32(o), self.values_u32(l));
                if let ([o], [l]) = (offs.as_slice(), lens.as_slice()) {
                    let start = *o as usize;
                    ranges.push(start..start.saturating_add(*l as usize));
                }
            }
            if let Some(e) = ifd.get(tag::RW2_JPG_FROM_RAW)
                && let Some(r) = self.value_range(e)
            {
                ranges.push(r);
            }
        }
        let mut out: Vec<Preview> = Vec::new();
        for r in ranges {
            if out.iter().any(|p| p.range == r) {
                continue;
            }
            if let Some(p) = Preview::check(self.data, r) {
                out.push(p);
            }
        }
        out
    }

    /// A copy of the file with the header magic set to 42, so a standard EXIF reader
    /// accepts RW2/ORF structures.
    pub fn normalized(&self) -> Vec<u8> {
        let mut v = self.data.to_vec();
        if self.magic != 42 {
            let m = if self.le {
                42u16.to_le_bytes()
            } else {
                42u16.to_be_bytes()
            };
            v[2..4].copy_from_slice(&m);
        }
        v
    }
}

/// An embedded JPEG stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    /// Byte range within the file.
    pub range: Range<usize>,
    /// Frame width.
    pub width: u32,
    /// Frame height.
    pub height: u32,
}

impl Preview {
    fn check(data: &[u8], range: Range<usize>) -> Option<Self> {
        let bytes = data.get(range.clone())?;
        let frame = jpeg::scan(bytes)?.frame?;
        frame.is_displayable().then(|| Self {
            range,
            width: u32::from(frame.width),
            height: u32::from(frame.height),
        })
    }

    /// Pixel count.
    pub fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// The largest displayable JPEG preview embedded in a RAW file, if any. Handles the
/// TIFF-structured formats and Fuji RAF.
pub fn largest_preview(data: &[u8]) -> Option<Preview> {
    if data.starts_with(b"FUJIFILMCCD-RAW") {
        return raf_preview(data);
    }
    Tiff::parse(data)?
        .embedded_jpegs()
        .into_iter()
        .max_by_key(|p| (p.pixels(), p.range.len()))
}

fn raf_preview(data: &[u8]) -> Option<Preview> {
    let be = |o: usize| {
        data.get(o..o + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    let (off, len) = (be(84)?, be(88)?);
    Preview::check(data, off..off.checked_add(len)?)
}

/// Locates the TIFF block holding the EXIF data of a RAF file (inside its JPEG).
pub fn raf_exif(data: &[u8]) -> Option<&[u8]> {
    let p = raf_preview(data)?;
    let jpeg = data.get(p.range)?;
    let info = jpeg::scan(jpeg)?;
    jpeg.get(info.exif?)
}
