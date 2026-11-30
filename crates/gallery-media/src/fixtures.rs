//! Synthetic media fixtures for tests (feature `fixtures`).
//!
//! Everything here is generated in memory: small encoded images, TIFF structures that
//! imitate camera RAW files (NEF, RW2, CR2, ARW, DNG, ORF) with an embedded JPEG
//! preview, EXIF blocks, XMP packets, and containers (PNG/WebP/HEIF) carrying them.
//! Nothing reads real photos. Panics are acceptable here: this is test-support code.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::missing_panics_doc)]

use std::io::Cursor;

use image::{ImageEncoder, Rgb, RgbImage};

/// A TIFF field value.
#[derive(Debug, Clone)]
pub enum Val {
    /// BYTE (1).
    Byte(Vec<u8>),
    /// ASCII (2); a NUL terminator is appended.
    Ascii(String),
    /// SHORT (3).
    Short(Vec<u16>),
    /// LONG (4).
    Long(Vec<u32>),
    /// RATIONAL (5).
    Rational(Vec<(u32, u32)>),
    /// SRATIONAL (10).
    SRational(Vec<(i32, i32)>),
    /// UNDEFINED (7).
    Undefined(Vec<u8>),
    /// LONG offsets of child IFDs written elsewhere in the file (SubIFDs, EXIF, GPS).
    Ifds(Vec<Ifd>),
    /// LONG offset of an opaque data blob (e.g. an embedded JPEG). The caller adds the
    /// matching length tag itself.
    BlobOffset(Vec<u8>),
}

/// One image file directory.
#[derive(Debug, Clone, Default)]
pub struct Ifd {
    /// Entries; written sorted by tag.
    pub entries: Vec<(u16, Val)>,
    /// Next IFD in the chain.
    pub next: Option<Box<Ifd>>,
}

impl Ifd {
    /// Empty IFD.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an entry (builder style).
    pub fn with(mut self, tag: u16, v: Val) -> Self {
        self.entries.push((tag, v));
        self
    }

    /// Sets the next IFD in the chain.
    pub fn then(mut self, next: Ifd) -> Self {
        self.next = Some(Box::new(next));
        self
    }
}

/// Serialises a TIFF structure.
#[derive(Debug, Clone)]
pub struct TiffBuilder {
    /// Little-endian (`II`) or big-endian (`MM`).
    pub little_endian: bool,
    /// Header magic: 42 for TIFF, 0x55 for Panasonic RW2, 0x4f52 for Olympus ORF.
    pub magic: u16,
    /// Bytes inserted after the 8-byte header before IFD0 (CR2 puts `CR\x02\0…` here).
    pub extra_header: Vec<u8>,
}

impl Default for TiffBuilder {
    fn default() -> Self {
        Self {
            little_endian: true,
            magic: 42,
            extra_header: Vec::new(),
        }
    }
}

struct W {
    le: bool,
    buf: Vec<u8>,
}

impl W {
    fn u16(&self, v: u16) -> [u8; 2] {
        if self.le {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    }
    fn u32(&self, v: u32) -> [u8; 4] {
        if self.le {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    }
    fn align(&mut self) {
        if self.buf.len() % 2 == 1 {
            self.buf.push(0);
        }
    }
    fn put_at(&mut self, at: usize, bytes: &[u8]) {
        self.buf[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn value_bytes(&mut self, v: &Val) -> (u16, u32, Vec<u8>) {
        match v {
            Val::Byte(b) => (1, b.len() as u32, b.clone()),
            Val::Ascii(s) => {
                let mut b = s.as_bytes().to_vec();
                b.push(0);
                (2, b.len() as u32, b)
            }
            Val::Short(v) => (
                3,
                v.len() as u32,
                v.iter().flat_map(|x| self.u16(*x)).collect(),
            ),
            Val::Long(v) => (
                4,
                v.len() as u32,
                v.iter().flat_map(|x| self.u32(*x)).collect(),
            ),
            Val::Rational(v) => (
                5,
                v.len() as u32,
                v.iter()
                    .flat_map(|(n, d)| {
                        let mut b = self.u32(*n).to_vec();
                        b.extend(self.u32(*d));
                        b
                    })
                    .collect(),
            ),
            Val::SRational(v) => (
                10,
                v.len() as u32,
                v.iter()
                    .flat_map(|(n, d)| {
                        let mut b = self.u32(*n as u32).to_vec();
                        b.extend(self.u32(*d as u32));
                        b
                    })
                    .collect(),
            ),
            Val::Undefined(b) => (7, b.len() as u32, b.clone()),
            Val::Ifds(ifds) => {
                let offs: Vec<u32> = ifds.iter().map(|i| self.ifd(i)).collect();
                (
                    4,
                    offs.len() as u32,
                    offs.iter().flat_map(|x| self.u32(*x)).collect(),
                )
            }
            Val::BlobOffset(data) => {
                self.align();
                let off = self.buf.len() as u32;
                self.buf.extend_from_slice(data);
                (4, 1, self.u32(off).to_vec())
            }
        }
    }

    /// Writes an IFD (and everything it points to); returns its offset.
    fn ifd(&mut self, ifd: &Ifd) -> u32 {
        self.align();
        let start = self.buf.len();
        let mut entries: Vec<&(u16, Val)> = ifd.entries.iter().collect();
        entries.sort_by_key(|(t, _)| *t);
        let n = entries.len();
        self.buf.resize(start + 2 + 12 * n + 4, 0);
        let count = self.u16(n as u16);
        self.put_at(start, &count);
        for (i, (tag, val)) in entries.iter().enumerate() {
            let (ty, cnt, bytes) = self.value_bytes(val);
            let at = start + 2 + 12 * i;
            let t = self.u16(*tag);
            let ty = self.u16(ty);
            let cnt = self.u32(cnt);
            self.put_at(at, &t);
            self.put_at(at + 2, &ty);
            self.put_at(at + 4, &cnt);
            if bytes.len() <= 4 {
                let mut v = [0u8; 4];
                v[..bytes.len()].copy_from_slice(&bytes);
                self.put_at(at + 8, &v);
            } else {
                self.align();
                let off = self.buf.len() as u32;
                self.buf.extend_from_slice(&bytes);
                let o = self.u32(off);
                self.put_at(at + 8, &o);
            }
        }
        if let Some(next) = &ifd.next {
            let off = self.ifd(next);
            let o = self.u32(off);
            self.put_at(start + 2 + 12 * n, &o);
        }
        start as u32
    }
}

impl TiffBuilder {
    /// Big-endian TIFF.
    pub fn big_endian() -> Self {
        Self {
            little_endian: false,
            ..Self::default()
        }
    }

    /// Serialises `ifd0` (with everything it references).
    pub fn build(&self, ifd0: &Ifd) -> Vec<u8> {
        let mut w = W {
            le: self.little_endian,
            buf: Vec::new(),
        };
        w.buf
            .extend_from_slice(if self.little_endian { b"II" } else { b"MM" });
        let magic = w.u16(self.magic);
        w.buf.extend_from_slice(&magic);
        w.buf.extend_from_slice(&[0; 4]);
        w.buf.extend_from_slice(&self.extra_header);
        let off = w.ifd(ifd0);
        let o = w.u32(off);
        w.put_at(4, &o);
        w.buf
    }
}

/// EXIF tags used by the fixtures.
pub mod tag {
    #![allow(missing_docs)]
    pub const NEW_SUBFILE_TYPE: u16 = 0x00fe;
    pub const IMAGE_WIDTH: u16 = 0x0100;
    pub const IMAGE_LENGTH: u16 = 0x0101;
    pub const BITS_PER_SAMPLE: u16 = 0x0102;
    pub const COMPRESSION: u16 = 0x0103;
    pub const PHOTOMETRIC: u16 = 0x0106;
    pub const IMAGE_DESCRIPTION: u16 = 0x010e;
    pub const MAKE: u16 = 0x010f;
    pub const MODEL: u16 = 0x0110;
    pub const STRIP_OFFSETS: u16 = 0x0111;
    pub const ORIENTATION: u16 = 0x0112;
    pub const SAMPLES_PER_PIXEL: u16 = 0x0115;
    pub const ROWS_PER_STRIP: u16 = 0x0116;
    pub const STRIP_BYTE_COUNTS: u16 = 0x0117;
    pub const DATE_TIME: u16 = 0x0132;
    pub const SUB_IFDS: u16 = 0x014a;
    pub const JPEG_IF_OFFSET: u16 = 0x0201;
    pub const JPEG_IF_LENGTH: u16 = 0x0202;
    pub const XMP: u16 = 0x02bc;
    pub const RW2_JPG_FROM_RAW: u16 = 0x002e;
    pub const EXPOSURE_TIME: u16 = 0x829a;
    pub const F_NUMBER: u16 = 0x829d;
    pub const EXIF_IFD: u16 = 0x8769;
    pub const GPS_IFD: u16 = 0x8825;
    pub const ISO: u16 = 0x8827;
    pub const DATE_TIME_ORIGINAL: u16 = 0x9003;
    pub const OFFSET_TIME_ORIGINAL: u16 = 0x9011;
    pub const FOCAL_LENGTH: u16 = 0x920a;
    pub const MAKER_NOTE: u16 = 0x927c;
    pub const SUBSEC_TIME_ORIGINAL: u16 = 0x9291;
    pub const PIXEL_X_DIMENSION: u16 = 0xa002;
    pub const PIXEL_Y_DIMENSION: u16 = 0xa003;
    pub const LENS_MODEL: u16 = 0xa434;
    pub const GPS_LAT_REF: u16 = 0x0001;
    pub const GPS_LAT: u16 = 0x0002;
    pub const GPS_LON_REF: u16 = 0x0003;
    pub const GPS_LON: u16 = 0x0004;
    pub const GPS_ALT_REF: u16 = 0x0005;
    pub const GPS_ALT: u16 = 0x0006;
}

/// Description of the EXIF block written by [`exif_tiff`].
#[derive(Debug, Clone)]
pub struct ExifSpec {
    /// Camera make.
    pub make: &'static str,
    /// Camera model.
    pub model: &'static str,
    /// EXIF orientation 1…8.
    pub orientation: u16,
    /// `DateTimeOriginal`.
    pub taken: &'static str,
    /// `OffsetTimeOriginal`.
    pub offset: Option<&'static str>,
    /// Whether to write GPS 59°56'24"N 30°18'36"E, 12.5 m.
    pub gps: bool,
    /// An Apple maker note carrying this Live Photo content identifier
    /// ([`apple_maker_note`]).
    pub apple_content_id: Option<&'static str>,
}

impl Default for ExifSpec {
    fn default() -> Self {
        Self {
            make: "TestCam",
            model: "Model 1",
            orientation: 1,
            taken: "2021:07:04 13:45:10",
            offset: Some("+03:00"),
            gps: true,
            apple_content_id: None,
        }
    }
}

/// An Apple maker note as iOS writes it: `Apple iOS\0`, version 1, big-endian, an IFD
/// whose offsets count from the start of the note, with a few entries around the
/// content identifier (tag 0x0011).
pub fn apple_maker_note(content_id: &str) -> Vec<u8> {
    let mut id = content_id.as_bytes().to_vec();
    id.push(0);
    let entries: [(u16, u16, u32, Option<&[u8]>); 3] = [
        (0x0001, 9, 1, None),
        (0x0011, 2, id.len() as u32, Some(&id)),
        (0x0014, 9, 4, None),
    ];
    let mut n = b"Apple iOS\0\0\x01MM".to_vec();
    n.extend((entries.len() as u16).to_be_bytes());
    let data_at = 14 + 2 + 12 * entries.len() + 4;
    let mut data = Vec::new();
    for (tag, ty, count, value) in entries {
        n.extend(tag.to_be_bytes());
        n.extend(ty.to_be_bytes());
        n.extend(count.to_be_bytes());
        match value {
            Some(v) => {
                n.extend(((data_at + data.len()) as u32).to_be_bytes());
                data.extend_from_slice(v);
            }
            None => n.extend(1u32.to_be_bytes()),
        }
    }
    n.extend(0u32.to_be_bytes());
    n.extend(data);
    n
}

/// The IFD0 entries (without the chain) of an EXIF block.
pub fn exif_ifd0(spec: &ExifSpec) -> Ifd {
    let mut exif = Ifd::new()
        .with(tag::EXPOSURE_TIME, Val::Rational(vec![(1, 250)]))
        .with(tag::F_NUMBER, Val::Rational(vec![(28, 10)]))
        .with(tag::ISO, Val::Short(vec![400]))
        .with(tag::DATE_TIME_ORIGINAL, Val::Ascii(spec.taken.into()))
        .with(tag::SUBSEC_TIME_ORIGINAL, Val::Ascii("25".into()))
        .with(tag::FOCAL_LENGTH, Val::Rational(vec![(50, 1)]))
        .with(tag::LENS_MODEL, Val::Ascii("Test Lens 50mm".into()));
    if let Some(o) = spec.offset {
        exif = exif.with(tag::OFFSET_TIME_ORIGINAL, Val::Ascii(o.into()));
    }
    if let Some(id) = spec.apple_content_id {
        exif = exif.with(tag::MAKER_NOTE, Val::Undefined(apple_maker_note(id)));
    }
    let mut ifd0 = Ifd::new()
        .with(tag::MAKE, Val::Ascii(spec.make.into()))
        .with(tag::MODEL, Val::Ascii(spec.model.into()))
        .with(tag::ORIENTATION, Val::Short(vec![spec.orientation]))
        .with(tag::EXIF_IFD, Val::Ifds(vec![exif]));
    if spec.gps {
        let gps = Ifd::new()
            .with(tag::GPS_LAT_REF, Val::Ascii("N".into()))
            .with(tag::GPS_LAT, Val::Rational(vec![(59, 1), (56, 1), (24, 1)]))
            .with(tag::GPS_LON_REF, Val::Ascii("E".into()))
            .with(tag::GPS_LON, Val::Rational(vec![(30, 1), (18, 1), (36, 1)]))
            .with(tag::GPS_ALT_REF, Val::Byte(vec![0]))
            .with(tag::GPS_ALT, Val::Rational(vec![(25, 2)]));
        ifd0 = ifd0.with(tag::GPS_IFD, Val::Ifds(vec![gps]));
    }
    ifd0
}

/// A standalone little-endian TIFF-structured EXIF block (APP1 / `eXIf` payload).
pub fn exif_tiff(spec: &ExifSpec) -> Vec<u8> {
    TiffBuilder::default().build(&exif_ifd0(spec))
}

/// A recognisable test pattern: four coloured quadrants (red TL, green TR, blue BL,
/// white BR) so orientation can be checked by sampling corners.
pub fn quadrants(w: u32, h: u32) -> RgbImage {
    RgbImage::from_fn(w, h, |x, y| match (x < w / 2, y < h / 2) {
        (true, true) => Rgb([255, 0, 0]),
        (false, true) => Rgb([0, 255, 0]),
        (true, false) => Rgb([0, 0, 255]),
        (false, false) => Rgb([255, 255, 255]),
    })
}

/// Encodes `img` as baseline JPEG.
pub fn jpeg(img: &RgbImage, quality: u8) -> Vec<u8> {
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .unwrap();
    out
}

/// Inserts an APP segment (marker `0xFFE0 + n`) right after SOI.
pub fn jpeg_insert_app(jpeg: &[u8], n: u8, payload: &[u8]) -> Vec<u8> {
    assert!(jpeg.starts_with(&[0xff, 0xd8]));
    let len = u16::try_from(payload.len() + 2).unwrap();
    let mut out = vec![0xff, 0xd8, 0xff, 0xe0 + n];
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// A JPEG of `img` with an EXIF APP1 block.
pub fn jpeg_with_exif(img: &RgbImage, spec: &ExifSpec) -> Vec<u8> {
    let mut app1 = b"Exif\0\0".to_vec();
    app1.extend(exif_tiff(spec));
    jpeg_insert_app(&jpeg(img, 90), 1, &app1)
}

/// Adds an XMP APP1 packet to a JPEG.
pub fn jpeg_with_xmp(jpeg: &[u8], xmp: &str) -> Vec<u8> {
    let mut app1 = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
    app1.extend_from_slice(xmp.as_bytes());
    jpeg_insert_app(jpeg, 1, &app1)
}

/// Adds an ICC profile (single APP2 chunk) to a JPEG.
pub fn jpeg_with_icc(jpeg: &[u8], icc: &[u8]) -> Vec<u8> {
    let mut app2 = b"ICC_PROFILE\0\x01\x01".to_vec();
    app2.extend_from_slice(icc);
    jpeg_insert_app(jpeg, 2, &app2)
}

/// A sample XMP packet with title, description, keywords and rating.
pub fn sample_xmp() -> String {
    r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmlns:dc="http://purl.org/dc/elements/1.1/" xmp:Rating="4">
   <dc:title><rdf:Alt><rdf:li xml:lang="x-default">Белые ночи &amp; мосты</rdf:li></rdf:Alt></dc:title>
   <dc:description><rdf:Alt><rdf:li xml:lang="x-default">Caption text</rdf:li></rdf:Alt></dc:description>
   <dc:subject><rdf:Bag><rdf:li>bridge</rdf:li><rdf:li>Петербург</rdf:li></rdf:Bag></dc:subject>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#
        .to_string()
}

/// CRC-32 (IEEE), as used by PNG chunks.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Encodes `img` as PNG.
pub fn png(img: &RgbImage) -> Vec<u8> {
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .unwrap();
    out
}

/// Inserts a PNG chunk right after IHDR.
pub fn png_insert_chunk(png: &[u8], kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    // Signature (8) + IHDR chunk (4 len + 4 type + 13 data + 4 crc).
    let at = 8 + 25;
    let mut chunk = (data.len() as u32).to_be_bytes().to_vec();
    let mut body = kind.to_vec();
    body.extend_from_slice(data);
    chunk.extend_from_slice(&body);
    chunk.extend_from_slice(&crc32(&body).to_be_bytes());
    let mut out = png[..at].to_vec();
    out.extend(chunk);
    out.extend_from_slice(&png[at..]);
    out
}

/// A PNG of `img` with an `eXIf` chunk.
pub fn png_with_exif(img: &RgbImage, spec: &ExifSpec) -> Vec<u8> {
    png_insert_chunk(&png(img), b"eXIf", &exif_tiff(spec))
}

/// A PNG with an `iTXt` XMP chunk.
pub fn png_with_xmp(png: &[u8], xmp: &str) -> Vec<u8> {
    let mut data = b"XML:com.adobe.xmp\0\0\0\0\0".to_vec();
    data.extend_from_slice(xmp.as_bytes());
    png_insert_chunk(png, b"iTXt", &data)
}

/// A PNG of `img` with an embedded ICC profile (`iCCP`).
pub fn png_with_icc(img: &RgbImage, icc: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = image::codecs::png::PngEncoder::new(&mut out);
    enc.set_icc_profile(icc.to_vec()).unwrap();
    enc.write_image(
        img.as_raw(),
        img.width(),
        img.height(),
        image::ExtendedColorType::Rgb8,
    )
    .unwrap();
    out
}

/// Lossless WebP of `img`, wrapped in a VP8X container with an EXIF chunk.
pub fn webp_with_exif(img: &RgbImage, spec: &ExifSpec) -> Vec<u8> {
    let mut simple = Vec::new();
    image::codecs::webp::WebPEncoder::new_lossless(&mut simple)
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .unwrap();
    // simple = RIFF size WEBP VP8L…
    let vp8l = &simple[12..];
    let exif = exif_tiff(spec);
    let mut body = b"WEBP".to_vec();
    body.extend_from_slice(b"VP8X");
    body.extend_from_slice(&10u32.to_le_bytes());
    body.push(0x08); // EXIF flag
    body.extend_from_slice(&[0, 0, 0]);
    let w1 = img.width() - 1;
    let h1 = img.height() - 1;
    body.extend_from_slice(&w1.to_le_bytes()[..3]);
    body.extend_from_slice(&h1.to_le_bytes()[..3]);
    body.extend_from_slice(vp8l);
    body.extend_from_slice(b"EXIF");
    body.extend_from_slice(&(exif.len() as u32).to_le_bytes());
    body.extend_from_slice(&exif);
    if exif.len() % 2 == 1 {
        body.push(0);
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend(body);
    out
}

/// Encodes `img` as an uncompressed TIFF via `image`.
pub fn tiff(img: &RgbImage) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image::codecs::tiff::TiffEncoder::new(&mut out)
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .unwrap();
    out.into_inner()
}

/// Camera RAW flavours imitated by [`raw_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawKind {
    /// Nikon NEF: small preview in IFD0, full JPEG in a SubIFD (JPEGInterchangeFormat).
    Nef,
    /// Panasonic RW2: `IIU\0` header, JpgFromRaw (0x2e) blob in IFD0.
    Rw2,
    /// Canon CR2: `CR\x02\0` after the header, IFD0 strip with old-JPEG compression,
    /// IFD3 with a lossless-JPEG (SOF3) "raw" strip that must not be picked.
    Cr2,
    /// Sony ARW: preview through JPEGInterchangeFormat in IFD0.
    Arw,
    /// Adobe DNG: thumbnail in IFD0, preview JPEG in a SubIFD with NewSubFileType=1.
    Dng,
    /// Olympus ORF: `IIRO` header.
    Orf,
}

/// A fake lossless-JPEG (SOF3) stream as found in CR2/DNG raw data: must be ignored
/// by the preview extractor.
pub fn fake_lossless_jpeg(w: u16, h: u16, len: usize) -> Vec<u8> {
    let mut v = vec![0xff, 0xd8, 0xff, 0xc3, 0x00, 0x0b, 0x0e];
    v.extend_from_slice(&h.to_be_bytes());
    v.extend_from_slice(&w.to_be_bytes());
    v.extend_from_slice(&[1, 1, 0x11, 0]);
    v.resize(len, 0x55);
    v.extend_from_slice(&[0xff, 0xd9]);
    v
}

/// A TIFF-structured "RAW" file containing a full-size embedded JPEG of `img` (plus a
/// smaller thumbnail and, where the real format has one, a decoy raw strip) and the
/// EXIF block of `spec`.
pub fn raw_file(kind: RawKind, img: &RgbImage, spec: &ExifSpec) -> Vec<u8> {
    let big = jpeg(img, 85);
    let small_img =
        image::imageops::thumbnail(img, (img.width() / 4).max(1), (img.height() / 4).max(1));
    let small = jpeg(&small_img, 70);
    let (w, h) = (img.width(), img.height());
    let base = exif_ifd0(spec);
    let decoy = fake_lossless_jpeg(w as u16 * 2, h as u16 * 2, big.len() * 3);
    match kind {
        RawKind::Nef => {
            let sub_full = Ifd::new()
                .with(tag::NEW_SUBFILE_TYPE, Val::Long(vec![1]))
                .with(tag::COMPRESSION, Val::Short(vec![6]))
                .with(tag::JPEG_IF_OFFSET, Val::BlobOffset(big.clone()))
                .with(tag::JPEG_IF_LENGTH, Val::Long(vec![big.len() as u32]));
            let sub_raw = Ifd::new()
                .with(tag::NEW_SUBFILE_TYPE, Val::Long(vec![0]))
                .with(tag::IMAGE_WIDTH, Val::Long(vec![w * 2]))
                .with(tag::IMAGE_LENGTH, Val::Long(vec![h * 2]))
                .with(tag::COMPRESSION, Val::Short(vec![34713]))
                .with(tag::STRIP_OFFSETS, Val::BlobOffset(decoy.clone()))
                .with(tag::STRIP_BYTE_COUNTS, Val::Long(vec![decoy.len() as u32]));
            let ifd0 = base
                .with(tag::NEW_SUBFILE_TYPE, Val::Long(vec![1]))
                .with(tag::COMPRESSION, Val::Short(vec![1]))
                .with(tag::JPEG_IF_OFFSET, Val::BlobOffset(small.clone()))
                .with(tag::JPEG_IF_LENGTH, Val::Long(vec![small.len() as u32]))
                .with(tag::SUB_IFDS, Val::Ifds(vec![sub_full, sub_raw]));
            TiffBuilder::big_endian().build(&ifd0)
        }
        RawKind::Rw2 => {
            let ifd0 = base
                .with(tag::IMAGE_WIDTH, Val::Long(vec![w * 2]))
                .with(tag::IMAGE_LENGTH, Val::Long(vec![h * 2]))
                .with(tag::RW2_JPG_FROM_RAW, Val::Undefined(big.clone()));
            TiffBuilder {
                magic: 0x55,
                ..TiffBuilder::default()
            }
            .build(&ifd0)
        }
        RawKind::Cr2 => {
            let ifd3 = Ifd::new()
                .with(tag::COMPRESSION, Val::Short(vec![6]))
                .with(tag::STRIP_OFFSETS, Val::BlobOffset(decoy.clone()))
                .with(tag::STRIP_BYTE_COUNTS, Val::Long(vec![decoy.len() as u32]));
            let ifd2 = Ifd::new()
                .with(tag::IMAGE_WIDTH, Val::Long(vec![w / 4]))
                .with(tag::IMAGE_LENGTH, Val::Long(vec![h / 4]))
                .with(tag::COMPRESSION, Val::Short(vec![1]))
                .then(ifd3);
            let ifd1 = Ifd::new()
                .with(tag::COMPRESSION, Val::Short(vec![6]))
                .with(tag::JPEG_IF_OFFSET, Val::BlobOffset(small.clone()))
                .with(tag::JPEG_IF_LENGTH, Val::Long(vec![small.len() as u32]))
                .then(ifd2);
            let ifd0 = base
                .with(tag::IMAGE_WIDTH, Val::Long(vec![w]))
                .with(tag::IMAGE_LENGTH, Val::Long(vec![h]))
                .with(tag::COMPRESSION, Val::Short(vec![6]))
                .with(tag::STRIP_OFFSETS, Val::BlobOffset(big.clone()))
                .with(tag::STRIP_BYTE_COUNTS, Val::Long(vec![big.len() as u32]))
                .then(ifd1);
            TiffBuilder {
                extra_header: b"CR\x02\0\0\0\0\0".to_vec(),
                ..TiffBuilder::default()
            }
            .build(&ifd0)
        }
        RawKind::Arw | RawKind::Orf => {
            let ifd1 = Ifd::new()
                .with(tag::COMPRESSION, Val::Short(vec![6]))
                .with(tag::JPEG_IF_OFFSET, Val::BlobOffset(small.clone()))
                .with(tag::JPEG_IF_LENGTH, Val::Long(vec![small.len() as u32]));
            let ifd0 = base
                .with(tag::JPEG_IF_OFFSET, Val::BlobOffset(big.clone()))
                .with(tag::JPEG_IF_LENGTH, Val::Long(vec![big.len() as u32]))
                .then(ifd1);
            TiffBuilder {
                magic: if kind == RawKind::Orf { 0x4f52 } else { 42 },
                ..TiffBuilder::default()
            }
            .build(&ifd0)
        }
        RawKind::Dng => {
            let preview = Ifd::new()
                .with(tag::NEW_SUBFILE_TYPE, Val::Long(vec![1]))
                .with(tag::IMAGE_WIDTH, Val::Long(vec![w]))
                .with(tag::IMAGE_LENGTH, Val::Long(vec![h]))
                .with(tag::COMPRESSION, Val::Short(vec![7]))
                .with(tag::PHOTOMETRIC, Val::Short(vec![6]))
                .with(tag::STRIP_OFFSETS, Val::BlobOffset(big.clone()))
                .with(tag::STRIP_BYTE_COUNTS, Val::Long(vec![big.len() as u32]));
            let raw = Ifd::new()
                .with(tag::NEW_SUBFILE_TYPE, Val::Long(vec![0]))
                .with(tag::COMPRESSION, Val::Short(vec![7]))
                .with(tag::STRIP_OFFSETS, Val::BlobOffset(decoy.clone()))
                .with(tag::STRIP_BYTE_COUNTS, Val::Long(vec![decoy.len() as u32]));
            let ifd0 = base
                .with(tag::NEW_SUBFILE_TYPE, Val::Long(vec![1]))
                .with(tag::COMPRESSION, Val::Short(vec![7]))
                .with(tag::STRIP_OFFSETS, Val::BlobOffset(small.clone()))
                .with(tag::STRIP_BYTE_COUNTS, Val::Long(vec![small.len() as u32]))
                .with(tag::SUB_IFDS, Val::Ifds(vec![raw, preview]));
            TiffBuilder::default().build(&ifd0)
        }
    }
}

/// Encodes `img` with `image` in `format` (BMP, GIF, …).
pub fn encode(img: &RgbImage, format: image::ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img.clone())
        .write_to(&mut out, format)
        .unwrap();
    out.into_inner()
}

/// An ICC profile for one of the standard RGB spaces (encoded by moxcms).
pub fn icc_profile(space: IccSpace) -> Vec<u8> {
    let p = match space {
        IccSpace::Srgb => moxcms::ColorProfile::new_srgb(),
        IccSpace::DisplayP3 => moxcms::ColorProfile::new_display_p3(),
        IccSpace::AdobeRgb => moxcms::ColorProfile::new_adobe_rgb(),
        IccSpace::LinearSrgb => {
            let mut p = moxcms::ColorProfile::new_srgb();
            let linear = Some(moxcms::ToneReprCurve::Parametric(vec![1.0]));
            p.red_trc.clone_from(&linear);
            p.green_trc.clone_from(&linear);
            p.blue_trc = linear;
            // The CICP tag would otherwise still say "sRGB transfer".
            p.cicp = None;
            p.description = None;
            p
        }
    };
    p.encode().unwrap()
}

/// Colour spaces for [`icc_profile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IccSpace {
    /// sRGB.
    Srgb,
    /// Display P3.
    DisplayP3,
    /// Adobe RGB (1998).
    AdobeRgb,
    /// sRGB primaries with linear tone curves.
    LinearSrgb,
}

// ---------------------------------------------------------------------------------
// ISOBMFF / HEIF

fn bmff_box(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = u32::try_from(body.len() + 8)
        .unwrap()
        .to_be_bytes()
        .to_vec();
    v.extend_from_slice(typ);
    v.extend_from_slice(body);
    v
}

fn full_box(typ: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = (u32::from(version) << 24 | (flags & 0x00ff_ffff))
        .to_be_bytes()
        .to_vec();
    b.extend_from_slice(body);
    bmff_box(typ, &b)
}

/// One coded HEIF image item: `hvcC` and length-prefixed NAL units.
#[derive(Debug, Clone)]
pub struct HevcItem {
    /// `hvcC` payload.
    pub hvcc: Vec<u8>,
    /// Sample data (4-byte length-prefixed NAL units).
    pub data: Vec<u8>,
    /// Coded width.
    pub width: u32,
    /// Coded height.
    pub height: u32,
}

/// Description of a synthetic HEIC file built by [`heif_file`].
#[derive(Debug, Clone, Default)]
pub struct HeifSpec {
    /// One item (single image) or `rows × cols` tiles (grid, row-major).
    pub tiles: Vec<HevcItem>,
    /// Grid rows and columns; `None` = single image (`tiles[0]`).
    pub grid: Option<(u8, u8)>,
    /// `ispe` of the primary item (for grids: the output size, ≤ the tiled size).
    pub width: u32,
    /// See `width`.
    pub height: u32,
    /// `irot` (anticlockwise quarter turns).
    pub irot: Option<u8>,
    /// `imir` mode (ISO/IEC 23008-12:2022: 0 = top↔bottom, 1 = left↔right).
    pub imir: Option<u8>,
    /// `clap`: clean width, clean height, and the horizontal and vertical offsets of
    /// its centre from the image centre in **half** pixels. Associated before
    /// `irot`/`imir` (the order MIAF requires).
    pub clap: Option<(u32, u32, i32, i32)>,
    /// Attach `colr` (`nclx`, `prof`) to the grid's tiles instead of the grid item
    /// (as older iPhones do).
    pub colr_on_tiles: bool,
    /// [`heic_of`]: encode the tiles as 10-bit HEVC (Main 10).
    pub ten_bit: bool,
    /// `colr nclx`: primaries, transfer, matrix, full range.
    pub nclx: Option<(u16, u16, u16, bool)>,
    /// `colr prof` ICC profile.
    pub icc: Option<Vec<u8>>,
    /// TIFF-structured EXIF block stored as an `Exif` item.
    pub exif: Option<Vec<u8>>,
    /// XMP packet stored as a `mime` item.
    pub xmp: Option<String>,
}

/// Serialises a HEIC file (`ftyp heic`, `meta`, `mdat`) with absolute `iloc` offsets.
pub fn heif_file(spec: &HeifSpec) -> Vec<u8> {
    let ftyp = bmff_box(b"ftyp", b"heic\0\0\0\0mif1heic");
    // Payloads in mdat order: tiles…, exif, xmp.
    let mut payloads: Vec<Vec<u8>> = spec.tiles.iter().map(|t| t.data.clone()).collect();
    if let Some(e) = &spec.exif {
        let mut p = 0u32.to_be_bytes().to_vec();
        p.extend_from_slice(e);
        payloads.push(p);
    }
    if let Some(x) = &spec.xmp {
        payloads.push(x.as_bytes().to_vec());
    }
    let meta0 = heif_meta(spec, &payloads, 0);
    let base = ftyp.len() + meta0.len() + 8;
    let meta = heif_meta(spec, &payloads, u32::try_from(base).unwrap());
    assert_eq!(meta.len(), meta0.len());
    let mut mdat_body = Vec::new();
    for p in &payloads {
        mdat_body.extend_from_slice(p);
    }
    let mut out = ftyp;
    out.extend(meta);
    out.extend(bmff_box(b"mdat", &mdat_body));
    out
}

fn heif_meta(spec: &HeifSpec, payloads: &[Vec<u8>], data_base: u32) -> Vec<u8> {
    // Item ids: 1 = primary (single image or grid), tiles 10.., exif 2, xmp 3.
    let grid = spec.grid.is_some();
    let tile_ids: Vec<u16> = if grid {
        (0..spec.tiles.len()).map(|i| 10 + i as u16).collect()
    } else {
        vec![1]
    };
    let mut infe = Vec::new();
    let mut entry = |id: u16, typ: &[u8; 4], extra: &[u8]| {
        let mut b = id.to_be_bytes().to_vec();
        b.extend_from_slice(&0u16.to_be_bytes());
        b.extend_from_slice(typ);
        b.push(0); // empty name
        b.extend_from_slice(extra);
        infe.push(full_box(b"infe", 2, 0, &b));
    };
    if grid {
        entry(1, b"grid", &[]);
    }
    for id in &tile_ids {
        entry(*id, b"hvc1", &[]);
    }
    if spec.exif.is_some() {
        entry(2, b"Exif", &[]);
    }
    if spec.xmp.is_some() {
        entry(3, b"mime", b"application/rdf+xml\0");
    }
    let mut iinf_body = u16::try_from(infe.len()).unwrap().to_be_bytes().to_vec();
    for e in &infe {
        iinf_body.extend_from_slice(e);
    }
    let iinf = full_box(b"iinf", 0, 0, &iinf_body);

    // iloc v1: offset 4, length 4, base 0, index 0; grid data in idat (method 1).
    let grid_data: Option<Vec<u8>> = spec.grid.map(|(rows, cols)| {
        let mut g = vec![0u8, 0, rows - 1, cols - 1];
        g.extend_from_slice(&u16::try_from(spec.width).unwrap().to_be_bytes());
        g.extend_from_slice(&u16::try_from(spec.height).unwrap().to_be_bytes());
        g
    });
    let mut locs: Vec<(u16, u16, u32, u32)> = Vec::new(); // id, method, offset, len
    let mut off = data_base;
    let mut ids_in_order: Vec<u16> = tile_ids.clone();
    if spec.exif.is_some() {
        ids_in_order.push(2);
    }
    if spec.xmp.is_some() {
        ids_in_order.push(3);
    }
    for (id, p) in ids_in_order.iter().zip(payloads) {
        let len = u32::try_from(p.len()).unwrap();
        locs.push((*id, 0, off, len));
        off += len;
    }
    if let Some(g) = &grid_data {
        locs.push((1, 1, 0, u32::try_from(g.len()).unwrap()));
    }
    let mut iloc_body = vec![0x44, 0x00];
    iloc_body.extend_from_slice(&u16::try_from(locs.len()).unwrap().to_be_bytes());
    for (id, method, o, l) in &locs {
        iloc_body.extend_from_slice(&id.to_be_bytes());
        iloc_body.extend_from_slice(&method.to_be_bytes());
        iloc_body.extend_from_slice(&0u16.to_be_bytes()); // data reference
        iloc_body.extend_from_slice(&1u16.to_be_bytes()); // extent count
        iloc_body.extend_from_slice(&o.to_be_bytes());
        iloc_body.extend_from_slice(&l.to_be_bytes());
    }
    let iloc = full_box(b"iloc", 1, 0, &iloc_body);

    // Properties (1-based): 1 hvcC, 2 ispe(tile), 3 ispe(primary), then optional.
    let first = &spec.tiles[0];
    let ispe = |w: u32, h: u32| {
        let mut b = w.to_be_bytes().to_vec();
        b.extend_from_slice(&h.to_be_bytes());
        full_box(b"ispe", 0, 0, &b)
    };
    let mut props = vec![
        bmff_box(b"hvcC", &first.hvcc),
        ispe(first.width, first.height),
        ispe(spec.width, spec.height),
    ];
    let mut primary_assoc: Vec<u8> = if grid { vec![3] } else { vec![0x81, 3] };
    let mut tile_assoc: Vec<u8> = vec![0x81, 2];
    let colr_on_tiles = grid && spec.colr_on_tiles;
    let mut push_prop = |b: Vec<u8>, essential: bool, props: &mut Vec<Vec<u8>>| {
        props.push(b);
        let ix = u8::try_from(props.len()).unwrap();
        primary_assoc.push(if essential { 0x80 | ix } else { ix });
    };
    let mut colr = Vec::new();
    if let Some((p, t, m, f)) = spec.nclx {
        let mut b = b"nclx".to_vec();
        b.extend_from_slice(&p.to_be_bytes());
        b.extend_from_slice(&t.to_be_bytes());
        b.extend_from_slice(&m.to_be_bytes());
        b.push(if f { 0x80 } else { 0 });
        colr.push(bmff_box(b"colr", &b));
    }
    if let Some(icc) = &spec.icc {
        let mut b = b"prof".to_vec();
        b.extend_from_slice(icc);
        colr.push(bmff_box(b"colr", &b));
    }
    for c in colr {
        if colr_on_tiles {
            props.push(c);
            tile_assoc.push(u8::try_from(props.len()).unwrap());
        } else {
            push_prop(c, false, &mut props);
        }
    }
    if let Some((cw, ch, ho, vo)) = spec.clap {
        let mut b = Vec::new();
        for (n, d) in [(cw, 1u32), (ch, 1)] {
            b.extend_from_slice(&n.to_be_bytes());
            b.extend_from_slice(&d.to_be_bytes());
        }
        for n in [ho, vo] {
            b.extend_from_slice(&n.to_be_bytes());
            b.extend_from_slice(&2u32.to_be_bytes());
        }
        push_prop(bmff_box(b"clap", &b), true, &mut props);
    }
    if let Some(r) = spec.irot {
        push_prop(bmff_box(b"irot", &[r & 3]), true, &mut props);
    }
    if let Some(a) = spec.imir {
        push_prop(bmff_box(b"imir", &[a & 1]), true, &mut props);
    }
    let mut ipco_body = Vec::new();
    for p in &props {
        ipco_body.extend_from_slice(p);
    }
    let ipco = bmff_box(b"ipco", &ipco_body);
    let mut assoc: Vec<(u16, Vec<u8>)> = vec![(1, primary_assoc)];
    if grid {
        for id in &tile_ids {
            assoc.push((*id, tile_assoc.clone()));
        }
    }
    let mut ipma_body = u32::try_from(assoc.len()).unwrap().to_be_bytes().to_vec();
    for (id, a) in &assoc {
        ipma_body.extend_from_slice(&id.to_be_bytes());
        ipma_body.push(u8::try_from(a.len()).unwrap());
        ipma_body.extend_from_slice(a);
    }
    let ipma = full_box(b"ipma", 0, 0, &ipma_body);
    let mut iprp_body = ipco;
    iprp_body.extend(ipma);
    let iprp = bmff_box(b"iprp", &iprp_body);

    let mut iref_body = Vec::new();
    let mut reference = |typ: &[u8; 4], from: u16, to: &[u16]| {
        let mut b = from.to_be_bytes().to_vec();
        b.extend_from_slice(&u16::try_from(to.len()).unwrap().to_be_bytes());
        for t in to {
            b.extend_from_slice(&t.to_be_bytes());
        }
        iref_body.extend(bmff_box(typ, &b));
    };
    if grid {
        reference(b"dimg", 1, &tile_ids);
    }
    if spec.exif.is_some() {
        reference(b"cdsc", 2, &[1]);
    }
    if spec.xmp.is_some() {
        reference(b"cdsc", 3, &[1]);
    }
    let iref = full_box(b"iref", 0, 0, &iref_body);

    let mut hdlr = 0u32.to_be_bytes().to_vec();
    hdlr.extend_from_slice(b"pict");
    hdlr.extend_from_slice(&[0; 12]);
    hdlr.push(0);
    let mut meta_body = full_box(b"hdlr", 0, 0, &hdlr);
    meta_body.extend(full_box(b"pitm", 0, 0, &1u16.to_be_bytes()));
    meta_body.extend(iinf);
    meta_body.extend(iloc);
    meta_body.extend(iprp);
    if !iref_body.is_empty() {
        meta_body.extend(iref);
    }
    if let Some(g) = grid_data {
        meta_body.extend(bmff_box(b"idat", &g));
    }
    full_box(b"meta", 0, 0, &meta_body)
}

/// A HEIF item whose coded data is not HEVC at all: enough for the metadata reader
/// (and to exercise decode failures), without an encoder.
pub fn fake_hevc_item(width: u32, height: u32) -> HevcItem {
    let mut hvcc = vec![1u8];
    hvcc.extend_from_slice(&[0; 20]);
    hvcc.extend_from_slice(&[0xff, 0]);
    HevcItem {
        hvcc,
        data: vec![0, 0, 0, 4, 0x26, 0x01, 0xaf, 0x00],
        width,
        height,
    }
}

// ---------------------------------------------------------------------------------
// ffmpeg-generated fixtures (tests skip when ffmpeg is absent)

/// Whether `ffmpeg` and `ffprobe` are on `PATH`.
pub fn have_ffmpeg() -> bool {
    let ok = |p: &str| {
        std::process::Command::new(p)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    ok("ffmpeg") && ok("ffprobe")
}

fn ffmpeg(args: &[&std::ffi::OsStr]) -> Vec<u8> {
    let out = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .output()
        .expect("run ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// Encodes `img` (even dimensions) as one HEVC intra frame with ffmpeg/libx265.
/// The `hvcC` carries the parameter sets; its profile fields are left zero.
pub fn hevc_item(img: &RgbImage) -> HevcItem {
    hevc_item_depth(img, false)
}

/// [`hevc_item`], 10-bit (Main 10, `yuv420p10le`) when `ten_bit`.
pub fn hevc_item_depth(img: &RgbImage, ten_bit: bool) -> HevcItem {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("in.rgb");
    std::fs::write(&raw, img.as_raw()).unwrap();
    let size = format!("{}x{}", img.width(), img.height());
    let annexb = ffmpeg(&[
        "-f".as_ref(),
        "rawvideo".as_ref(),
        "-pix_fmt".as_ref(),
        "rgb24".as_ref(),
        "-s".as_ref(),
        size.as_ref(),
        "-i".as_ref(),
        raw.as_os_str(),
        "-frames:v".as_ref(),
        "1".as_ref(),
        "-c:v".as_ref(),
        "libx265".as_ref(),
        "-x265-params".as_ref(),
        "log-level=error:keyint=1".as_ref(),
        "-pix_fmt".as_ref(),
        if ten_bit { "yuv420p10le" } else { "yuv420p" }.as_ref(),
        "-f".as_ref(),
        "hevc".as_ref(),
        "pipe:1".as_ref(),
    ]);
    let nals = split_annexb(&annexb);
    let mut arrays: Vec<(u8, Vec<&[u8]>)> = Vec::new();
    let mut data = Vec::new();
    for nal in nals {
        let typ = (nal[0] >> 1) & 0x3f;
        if (32..=34).contains(&typ) {
            match arrays.iter_mut().find(|(t, _)| *t == typ) {
                Some((_, v)) => v.push(nal),
                None => arrays.push((typ, vec![nal])),
            }
        } else {
            data.extend_from_slice(&u32::try_from(nal.len()).unwrap().to_be_bytes());
            data.extend_from_slice(nal);
        }
    }
    let mut hvcc = vec![
        1u8, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 90, 0xf0, 0, 0xfc, 0xfd, 0xf8, 0xf8, 0, 0,
    ];
    hvcc.push(0x0f); // lengthSizeMinusOne = 3
    hvcc.push(u8::try_from(arrays.len()).unwrap());
    for (typ, list) in &arrays {
        hvcc.push(0x80 | typ);
        hvcc.extend_from_slice(&u16::try_from(list.len()).unwrap().to_be_bytes());
        for n in list {
            hvcc.extend_from_slice(&u16::try_from(n.len()).unwrap().to_be_bytes());
            hvcc.extend_from_slice(n);
        }
    }
    HevcItem {
        hvcc,
        data,
        width: img.width(),
        height: img.height(),
    }
}

fn split_annexb(d: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(d.len(), |n| n - 3);
        while e > s && d[e - 1] == 0 {
            e -= 1;
        }
        out.push(&d[s..e]);
    }
    out
}

/// A HEIC file of `img` coded as a `rows × cols` grid of HEVC tiles (or a single item
/// when both are 1), with the other `spec` fields (`tiles`, `grid`, `width`, `height`
/// are filled in here).
pub fn heic_of(img: &RgbImage, rows: u8, cols: u8, mut spec: HeifSpec) -> Vec<u8> {
    let (w, h) = img.dimensions();
    let tw = (w.div_ceil(u32::from(cols)) + 1) & !1;
    let th = (h.div_ceil(u32::from(rows)) + 1) & !1;
    let mut tiles = Vec::new();
    for r in 0..u32::from(rows) {
        for c in 0..u32::from(cols) {
            let tile = RgbImage::from_fn(tw, th, |x, y| {
                let (sx, sy) = ((c * tw + x).min(w - 1), (r * th + y).min(h - 1));
                *img.get_pixel(sx, sy)
            });
            tiles.push(hevc_item_depth(&tile, spec.ten_bit));
        }
    }
    spec.tiles = tiles;
    spec.grid = (rows > 1 || cols > 1).then_some((rows, cols));
    if spec.grid.is_some() {
        spec.width = w;
        spec.height = h;
    } else {
        spec.width = tw;
        spec.height = th;
    }
    heif_file(&spec)
}

/// Video fixtures for [`video_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoKind {
    /// QuickTime, H.264 + AAC, Apple-style metadata (creation date with offset,
    /// ISO 6709 location).
    Mov,
    /// MP4, H.264 + AAC, `creation_time`.
    Mp4,
    /// MP4, HEVC + AAC (not browser-playable everywhere → transcode).
    Mp4Hevc,
    /// AVI, MPEG-4 Part 2 + PCM.
    Avi,
    /// AVCHD-style M2TS (192-byte packets), MPEG-2 + AC-3, interlaced flag.
    Mts,
}

/// Live Photo content identifier of the [`VideoKind::Mov`] fixture.
pub const MOV_CONTENT_ID: &str = "5C1A4F0E-2B7D-4E8A-9C3F-0D6B7A1E2F30";

/// Generates a short (1 s, 10 fps) test video of `w × h` into `path`.
pub fn video_file(kind: VideoKind, w: u32, h: u32, path: &std::path::Path) {
    let size = format!("testsrc2=size={w}x{h}:rate=10:duration=1");
    let mut args: Vec<std::ffi::OsString> = [
        "-f",
        "lavfi",
        "-i",
        &size,
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=1",
    ]
    .iter()
    .map(Into::into)
    .collect();
    let extra: &[&str] = match kind {
        VideoKind::Mov => &[
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-metadata",
            "com.apple.quicktime.creationdate=2021-07-04T13:45:10+0300",
            "-metadata",
            "com.apple.quicktime.location.ISO6709=+59.9400+030.3100+012.500/",
            "-metadata",
            "com.apple.quicktime.make=Apple",
            "-metadata",
            "com.apple.quicktime.model=iPhone 12",
            "-metadata",
            "com.apple.quicktime.content.identifier=5C1A4F0E-2B7D-4E8A-9C3F-0D6B7A1E2F30",
            "-movflags",
            "use_metadata_tags",
            "-f",
            "mov",
        ],
        VideoKind::Mp4 => &[
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-metadata",
            "creation_time=2021-07-04T10:45:10Z",
            "-f",
            "mp4",
        ],
        VideoKind::Mp4Hevc => &[
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error",
            "-pix_fmt",
            "yuv420p",
            "-tag:v",
            "hvc1",
            "-c:a",
            "aac",
            "-f",
            "mp4",
        ],
        VideoKind::Avi => &["-c:v", "mpeg4", "-c:a", "pcm_s16le", "-f", "avi"],
        VideoKind::Mts => &[
            "-c:v",
            "mpeg2video",
            "-flags",
            "+ilme+ildct",
            "-top",
            "1",
            "-c:a",
            "ac3",
            "-f",
            "mpegts",
            "-mpegts_m2ts_mode",
            "1",
        ],
    };
    args.extend(extra.iter().map(Into::into));
    args.push(path.into());
    let refs: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsString::as_os_str).collect();
    ffmpeg(&refs);
}

/// Re-muxes `src` into `dst` (same container) with a display rotation tag.
pub fn video_with_rotation(src: &std::path::Path, dst: &std::path::Path, degrees: i32) {
    let rot = format!("rotate={degrees}");
    ffmpeg(&[
        "-i".as_ref(),
        src.as_os_str(),
        "-c".as_ref(),
        "copy".as_ref(),
        "-metadata:s:v:0".as_ref(),
        rot.as_ref(),
        dst.as_os_str(),
    ]);
}
