//! Minimal JPEG marker walker: frame header (SOF) and the metadata segments
//! (EXIF APP1, XMP APP1, ICC APP2). It never decodes entropy-coded data.

use std::ops::Range;

/// Frame header of a JPEG stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    /// SOF marker low byte (0xC0 baseline, 0xC1 extended, 0xC2 progressive,
    /// 0xC3 lossless, …).
    pub sof: u8,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Number of components.
    pub components: u8,
}

impl Frame {
    /// Whether this is a DCT frame an ordinary JPEG decoder can show (baseline,
    /// extended sequential or progressive, Huffman-coded). Lossless (SOF3) streams in
    /// CR2/DNG raw data are not.
    pub fn is_displayable(&self) -> bool {
        matches!(self.sof, 0xc0..=0xc2) && self.width > 0 && self.height > 0
    }
}

/// What [`scan`] found.
#[derive(Debug, Clone, Default)]
pub struct JpegInfo {
    /// The first frame header.
    pub frame: Option<Frame>,
    /// Payload range of the EXIF APP1 segment (TIFF data, after `Exif\0\0`).
    pub exif: Option<Range<usize>>,
    /// Payload range of the XMP APP1 segment (the XML packet).
    pub xmp: Option<Range<usize>>,
    /// Concatenated ICC profile chunks (APP2 `ICC_PROFILE`), in sequence order.
    pub icc: Option<Vec<u8>>,
}

const EXIF_ID: &[u8] = b"Exif\0\0";
const XMP_ID: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const ICC_ID: &[u8] = b"ICC_PROFILE\0";

/// Walks the marker segments up to the first scan (SOS). Returns `None` when `data`
/// does not start with SOI. Malformed segments end the walk; what was found so far is
/// returned.
pub fn scan(data: &[u8]) -> Option<JpegInfo> {
    if !data.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut info = JpegInfo::default();
    let mut icc_chunks: Vec<(u8, Range<usize>)> = Vec::new();
    let mut pos = 2usize;
    // Bounded: every iteration advances `pos` by at least 2.
    while pos + 4 <= data.len() {
        if data[pos] != 0xff {
            break;
        }
        let marker = data[pos + 1];
        if marker == 0xff {
            // Fill byte.
            pos += 1;
            continue;
        }
        if marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            pos += 2;
            continue;
        }
        if marker == 0xd9 || marker == 0xda {
            break;
        }
        let len = usize::from(u16::from_be_bytes([data[pos + 2], data[pos + 3]]));
        if len < 2 {
            break;
        }
        let start = pos + 4;
        let end = pos + 2 + len;
        let Some(seg) = data.get(start..end) else {
            break;
        };
        match marker {
            0xc0..=0xcf if marker != 0xc4 && marker != 0xc8 && marker != 0xcc => {
                if info.frame.is_none() && seg.len() >= 6 {
                    info.frame = Some(Frame {
                        sof: marker,
                        height: u16::from_be_bytes([seg[1], seg[2]]),
                        width: u16::from_be_bytes([seg[3], seg[4]]),
                        components: seg[5],
                    });
                }
            }
            0xe1 if seg.starts_with(EXIF_ID) && info.exif.is_none() => {
                info.exif = Some(start + EXIF_ID.len()..end);
            }
            0xe1 if seg.starts_with(XMP_ID) && info.xmp.is_none() => {
                info.xmp = Some(start + XMP_ID.len()..end);
            }
            0xe2 if seg.starts_with(ICC_ID) && seg.len() >= ICC_ID.len() + 2 => {
                let seq = seg[ICC_ID.len()];
                icc_chunks.push((seq, start + ICC_ID.len() + 2..end));
            }
            _ => {}
        }
        pos = end;
    }
    if !icc_chunks.is_empty() {
        icc_chunks.sort_by_key(|(seq, _)| *seq);
        let mut icc = Vec::new();
        for (_, r) in icc_chunks {
            icc.extend_from_slice(&data[r]);
        }
        info.icc = Some(icc);
    }
    Some(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_inputs_do_not_panic() {
        let mut d = vec![0xff, 0xd8, 0xff, 0xe1, 0x00, 0x10];
        d.extend_from_slice(b"Exif\0\0abc");
        for cut in 0..d.len() {
            let _ = scan(&d[..cut]);
        }
        assert!(scan(b"not a jpeg").is_none());
        // Zero-length segment ends the walk instead of looping.
        let info = scan(&[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x00, 0xff, 0xd9]).unwrap();
        assert!(info.frame.is_none());
    }
}
