//! Format detection from magic bytes (with the file extension as a tie-breaker for
//! TIFF-based RAW formats, which are otherwise indistinguishable from TIFF).

use std::io::Read;
use std::path::Path;

use gallery_types::media::{MediaFormat, MediaKind};

use crate::error::{MediaError, Result};

/// Number of leading bytes [`sniff_bytes`] looks at.
pub const SNIFF_LEN: usize = 512;

/// RAW extensions whose files carry a plain TIFF header.
const TIFF_RAW_EXTENSIONS: &[&str] = &[
    "nef", "nrw", "cr2", "arw", "srf", "sr2", "dng", "pef", "srw", "3fr", "erf", "kdc", "dcr",
    "mos", "mef", "iiq", "rwl", "raw", "orf", "rw2",
];

/// What a file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sniffed {
    /// Container / codec family.
    pub format: MediaFormat,
    /// Photo or video (sidecars are reported as photos and never decoded).
    pub kind: MediaKind,
}

impl Sniffed {
    fn new(format: MediaFormat) -> Self {
        let kind = if is_video_format(format) {
            MediaKind::Video
        } else {
            MediaKind::Photo
        };
        Self { format, kind }
    }
}

/// Whether the format is a video container.
pub fn is_video_format(format: MediaFormat) -> bool {
    matches!(
        format,
        MediaFormat::Mp4
            | MediaFormat::Mov
            | MediaFormat::Avi
            | MediaFormat::Mts
            | MediaFormat::Mkv
            | MediaFormat::Webm
            | MediaFormat::ThreeGp
    )
}

fn ext_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
}

/// Detects the format of the file at `path` from its first bytes.
pub fn sniff_path(path: &Path) -> Result<Option<Sniffed>> {
    let mut f = std::fs::File::open(path).map_err(|e| MediaError::io(path, e))?;
    let mut head = Vec::with_capacity(SNIFF_LEN);
    f.by_ref()
        .take(SNIFF_LEN as u64)
        .read_to_end(&mut head)
        .map_err(|e| MediaError::io(path, e))?;
    Ok(sniff_bytes(&head, ext_of(path).as_deref()))
}

/// Detects the format from the leading bytes; `ext` (lowercase, no dot) only decides
/// between TIFF and the TIFF-based RAW formats.
pub fn sniff_bytes(head: &[u8], ext: Option<&str>) -> Option<Sniffed> {
    let at = |off: usize, magic: &[u8]| head.get(off..off + magic.len()) == Some(magic);
    let fmt = if at(0, &[0xff, 0xd8, 0xff]) {
        MediaFormat::Jpeg
    } else if at(0, b"\x89PNG\r\n\x1a\n") {
        MediaFormat::Png
    } else if at(0, b"GIF87a") || at(0, b"GIF89a") {
        MediaFormat::Gif
    } else if at(0, b"BM") && head.len() >= 26 {
        MediaFormat::Bmp
    } else if at(0, b"RIFF") && at(8, b"WEBP") {
        MediaFormat::Webp
    } else if at(0, b"RIFF") && at(8, b"AVI ") {
        MediaFormat::Avi
    } else if at(0, b"II*\0") || at(0, b"MM\0*") {
        let raw_ext = ext.is_some_and(|e| TIFF_RAW_EXTENSIONS.contains(&e));
        if raw_ext || at(8, b"CR\x02") {
            MediaFormat::Raw
        } else {
            MediaFormat::Tiff
        }
    } else if at(0, b"IIU\0") || at(0, b"IIRO") || at(0, b"IIRS") || at(0, b"MMOR") {
        // Panasonic RW2 / Olympus ORF: TIFF structure with a non-standard magic.
        MediaFormat::Raw
    } else if at(0, b"FUJIFILMCCD-RAW") {
        MediaFormat::Raw
    } else if at(4, b"ftyp") {
        ftyp_format(head)?
    } else if at(0, &[0x1a, 0x45, 0xdf, 0xa3]) {
        if head.windows(4).any(|w| w == b"webm") {
            MediaFormat::Webm
        } else {
            MediaFormat::Mkv
        }
    } else if is_transport_stream(head) {
        MediaFormat::Mts
    } else if head.starts_with(b"<?xpacket") || head.starts_with(b"<x:xmpmeta") {
        MediaFormat::Xmp
    } else if at(4, b"moov") || at(4, b"mdat") || at(4, b"wide") || at(4, b"free") {
        // Old QuickTime files without `ftyp`.
        MediaFormat::Mov
    } else {
        return None;
    };
    Some(Sniffed::new(fmt))
}

fn is_transport_stream(head: &[u8]) -> bool {
    let sync = |off: usize| head.get(off) == Some(&0x47);
    // MPEG-TS: 188-byte packets; M2TS (AVCHD .mts): 192-byte packets with a 4-byte prefix.
    (sync(0) && sync(188) && (head.len() < 377 || sync(376))) || (sync(4) && sync(196))
}

fn ftyp_format(head: &[u8]) -> Option<MediaFormat> {
    let size = head
        .get(0..4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)?;
    let major = head.get(8..12)?;
    // `get` yields nothing when the box or the buffer ends before byte 16.
    let end = size.min(head.len());
    let compatible: Vec<&[u8]> = head
        .get(16..end)
        .unwrap_or(&[])
        .as_chunks::<4>()
        .0
        .iter()
        .map(<[u8; 4]>::as_slice)
        .collect();
    let has = |b: &[u8]| major == b || compatible.contains(&b);
    Some(if has(b"avif") || has(b"avis") {
        MediaFormat::Avif
    } else if [b"heic", b"heix", b"heim", b"heis", b"mif1"]
        .iter()
        .any(|b| has(*b))
        || [b"hevc", b"hevx", b"msf1"].iter().any(|b| major == *b)
    {
        // Still-image brands count wherever they are listed: `mif1` in the compatible
        // list claims a primary image item whatever the major brand. Image-sequence
        // brands count only as the major brand, since a playable MP4 may also list them.
        MediaFormat::Heif
    } else if major == b"crx " {
        // Canon CR3 (ISOBMFF RAW).
        MediaFormat::Raw
    } else if major == b"qt  " {
        MediaFormat::Mov
    } else if major.starts_with(b"3g") {
        MediaFormat::ThreeGp
    } else {
        MediaFormat::Mp4
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_numbers() {
        let s = |b: &[u8], e: Option<&str>| sniff_bytes(b, e).map(|s| s.format);
        assert_eq!(s(&[0xff, 0xd8, 0xff, 0xe0], None), Some(MediaFormat::Jpeg));
        assert_eq!(s(b"II*\0\x08\0\0\0", None), Some(MediaFormat::Tiff));
        assert_eq!(s(b"II*\0\x08\0\0\0", Some("nef")), Some(MediaFormat::Raw));
        assert_eq!(s(b"II*\0\x10\0\0\0CR\x02\0", None), Some(MediaFormat::Raw));
        assert_eq!(s(b"IIU\0\x08\0\0\0", None), Some(MediaFormat::Raw));
        let ftyp = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic".to_vec();
        assert_eq!(s(&ftyp, None), Some(MediaFormat::Heif));
        // HEIF still-image brands are honoured in the compatible list too.
        for brand in [b"heic", b"heix", b"mif1"] {
            let mut f = b"\0\0\0\x18ftypisom\0\0\0\0iso2xxxx".to_vec();
            f[20..24].copy_from_slice(brand);
            assert_eq!(s(&f, None), Some(MediaFormat::Heif), "{brand:?}");
        }
        // An image-sequence brand only in the compatible list leaves a video a video.
        assert_eq!(
            s(b"\0\0\0\x18ftypisom\0\0\0\0iso2msf1", None),
            Some(MediaFormat::Mp4)
        );
        assert_eq!(
            s(b"\0\0\0\x18ftypmsf1\0\0\0\0iso2msf1", None),
            Some(MediaFormat::Heif)
        );
        let mut ftyp = b"\0\0\0\x18ftypheic\0\0\0\0isomiso2".to_vec();
        ftyp[8..12].copy_from_slice(b"qt  ");
        assert_eq!(s(&ftyp, None), Some(MediaFormat::Mov));
        ftyp[8..12].copy_from_slice(b"isom");
        assert_eq!(s(&ftyp, None), Some(MediaFormat::Mp4));
        ftyp[8..12].copy_from_slice(b"avif");
        assert_eq!(s(&ftyp, None), Some(MediaFormat::Avif));
        assert_eq!(s(b"", None), None);
        assert!(s(b"\0\0\0\x08ftyp", None).is_none());
        // Truncated `ftyp` heads (shorter than its fixed fields) must not panic.
        for n in 8..16 {
            let _ = s(&b"\0\0\0\x18ftypheic\0\0\0\0"[..n], None);
        }
        let mut ts = vec![0u8; 400];
        ts[0] = 0x47;
        ts[188] = 0x47;
        ts[376] = 0x47;
        assert_eq!(s(&ts, None), Some(MediaFormat::Mts));
    }
}
