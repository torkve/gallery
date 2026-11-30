//! Minimal ISOBMFF/HEIF item reader (ISO/IEC 14496-12, 23008-12).
//!
//! Reads just enough of the `meta` box to find the primary image item, its coded
//! data (single item or `grid` of tiles), its codec configuration (`hvcC`/`av1C`),
//! size (`ispe`), transformations (`irot`, `imir`), colour (`colr`) and the Exif/XMP
//! metadata items. Used for metadata on every build and for the ffmpeg-based decode
//! fallback. All offsets are bounds-checked; counts are capped.

use std::ops::Range;

const MAX_BOXES: usize = 4096;
const MAX_ITEMS: usize = 4096;
const MAX_EXTENTS: usize = 64;

/// A box: type and payload range within the file.
#[derive(Debug, Clone)]
struct BoxRef {
    typ: [u8; 4],
    body: Range<usize>,
}

/// Iterates the boxes laid out back to back in `data[range]`.
fn boxes(data: &[u8], range: Range<usize>) -> Vec<BoxRef> {
    let mut out = Vec::new();
    let mut pos = range.start;
    let end = range.end.min(data.len());
    while pos + 8 <= end && out.len() < MAX_BOXES {
        let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let mut typ = [0u8; 4];
        typ.copy_from_slice(&data[pos + 4..pos + 8]);
        let (header, size) = match size32 {
            0 => (8usize, (end - pos) as u64),
            1 => {
                let Some(b) = data.get(pos + 8..pos + 16) else {
                    break;
                };
                let mut a = [0u8; 8];
                a.copy_from_slice(b);
                (16, u64::from_be_bytes(a))
            }
            n => (8, u64::from(n)),
        };
        let Ok(size) = usize::try_from(size) else {
            break;
        };
        if size < header || pos.checked_add(size).is_none_or(|e| e > end) {
            break;
        }
        out.push(BoxRef {
            typ,
            body: pos + header..pos + size,
        });
        pos += size;
    }
    out
}

/// Big-endian cursor over a box payload.
struct Rd<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Rd<'a> {
    fn new(d: &'a [u8]) -> Self {
        Self { d, p: 0 }
    }
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let b = self.d.get(self.p..self.p.checked_add(n)?)?;
        self.p += n;
        Some(b)
    }
    fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.bytes(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        self.bytes(4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn i32(&mut self) -> Option<i32> {
        self.bytes(4)
            .map(|b| i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn uint(&mut self, size: u8) -> Option<u64> {
        Some(match size {
            0 => 0,
            4 => u64::from(self.u32()?),
            8 => {
                let b = self.bytes(8)?;
                let mut a = [0u8; 8];
                a.copy_from_slice(b);
                u64::from_be_bytes(a)
            }
            _ => return None,
        })
    }
    fn cstr(&mut self) -> Option<&'a [u8]> {
        let rest = self.d.get(self.p..)?;
        let n = rest.iter().position(|&b| b == 0)?;
        self.p += n + 1;
        Some(&rest[..n])
    }
    /// FullBox version and flags.
    fn full(&mut self) -> Option<(u8, u32)> {
        let v = self.u32()?;
        Some(((v >> 24) as u8, v & 0x00ff_ffff))
    }
}

/// Codec of a coded image item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// `hvc1`: HEVC.
    Hevc,
    /// `av01`: AV1.
    Av1,
}

/// A HEIF `colr` box of type `nclx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nclx {
    /// Colour primaries (ITU-T H.273).
    pub primaries: u16,
    /// Transfer characteristics.
    pub transfer: u16,
    /// Matrix coefficients.
    pub matrix: u16,
    /// Full-range flag.
    pub full_range: bool,
}

/// A geometric transformation property, in association order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transform {
    /// `irot`: anticlockwise rotation by `n × 90°`.
    Rotate(u8),
    /// `imir`: mirror; `true` = about the horizontal axis (top↔bottom).
    ///
    /// ISO/IEC 23008-12:2022 §6.5.12: `mode` 0 exchanges the top and bottom parts
    /// (EXIF orientation 4), `mode` 1 the left and right parts (EXIF 2); libheif and
    /// libavif read it the same way.
    Mirror(bool),
}

/// A rectangle of pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Left column.
    pub x: u32,
    /// Top row.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

/// A `clap` (clean aperture) property: sizes and centre offsets as fractions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Clap {
    width: (u32, u32),
    height: (u32, u32),
    horiz_off: (i32, u32),
    vert_off: (i32, u32),
}

impl Clap {
    /// The clean aperture inside a `w × h` image with libheif's rounding
    /// (`Box_clap::get_crop`, libheif 1.23): the left edge truncated, the top edge
    /// rounded half up, the right/bottom edge `round(start + clean − 1)`; then
    /// clamped to the image. `None` when a denominator is zero or nothing is left.
    fn rect(&self, w: u32, h: u32) -> Option<Rect> {
        let (x0, x1) = clap_span(self.width, self.horiz_off, w, false)?;
        let (y0, y1) = clap_span(self.height, self.vert_off, h, true)?;
        Some(Rect {
            x: x0,
            y: y0,
            width: x1 - x0 + 1,
            height: y1 - y0 + 1,
        })
    }
}

/// First and last pixel (inclusive, clamped to `0..size`) of a clean-aperture span of
/// `clean` pixels centred `off` pixels from the centre of `size` pixels. The start is
/// truncated (`round_start == false`) or rounded half up, as libheif does for the left
/// and the top edge; integer division truncates towards zero as in C++.
fn clap_span(
    clean: (u32, u32),
    off: (i32, u32),
    size: u32,
    round_start: bool,
) -> Option<(u32, u32)> {
    let (cn, cd) = (i128::from(clean.0), i128::from(clean.1));
    let (on, od) = (i128::from(off.0), i128::from(off.1));
    if cd == 0 || od == 0 || size == 0 {
        return None;
    }
    // start = off + (size − 1)/2 − (clean − 1)/2 over the denominator 2·od·cd.
    let den = 2 * od * cd;
    let num = 2 * on * cd + (i128::from(size) - 1) * od * cd - (cn - cd) * od;
    let start = if round_start {
        (num + den / 2) / den
    } else {
        num / den
    };
    // end = round(clean − 1 + start) over the denominator cd.
    let end = ((cn - cd) + start * cd + cd / 2) / cd;
    let start = start.max(0);
    let end = end.min(i128::from(size) - 1);
    if start > end {
        return None;
    }
    Some((u32::try_from(start).ok()?, u32::try_from(end).ok()?))
}

/// Maps a rectangle given in the coordinates of an image after `transforms` back to
/// the coordinates of the `w × h` image the transforms were applied to.
pub(crate) fn unmap_rect(r: Rect, transforms: &[Transform], w: u32, h: u32) -> Rect {
    // Image size before each transformation.
    let mut dims = Vec::with_capacity(transforms.len());
    let (mut cw, mut ch) = (w, h);
    for t in transforms {
        dims.push((cw, ch));
        if let Transform::Rotate(n) = t
            && n % 2 == 1
        {
            (cw, ch) = (ch, cw);
        }
    }
    // Corners as inclusive coordinates.
    let (mut x0, mut y0) = (r.x, r.y);
    let (mut x1, mut y1) = (
        r.x + r.width.saturating_sub(1),
        r.y + r.height.saturating_sub(1),
    );
    for (t, &(pw, ph)) in transforms.iter().zip(&dims).rev() {
        let back = |(x, y): (u32, u32)| -> (u32, u32) {
            match *t {
                Transform::Rotate(n) => {
                    // A quarter turn anticlockwise maps (x, y) of an `a × b` image to
                    // (y, a − 1 − x); undo the `n` turns last to first. Before turn
                    // `k` the image is `pw` wide for even `k`, `ph` wide for odd.
                    let (mut x, mut y) = (x, y);
                    for k in (0..n % 4).rev() {
                        let a = if k % 2 == 0 { pw } else { ph };
                        (x, y) = (a.saturating_sub(1).saturating_sub(y), x);
                    }
                    (x, y)
                }
                Transform::Mirror(true) => (x, ph.saturating_sub(1).saturating_sub(y)),
                Transform::Mirror(false) => (pw.saturating_sub(1).saturating_sub(x), y),
            }
        };
        let (ax, ay) = back((x0, y0));
        let (bx, by) = back((x1, y1));
        (x0, x1) = (ax.min(bx), ax.max(bx));
        (y0, y1) = (ay.min(by), ay.max(by));
    }
    Rect {
        x: x0,
        y: y0,
        width: x1 - x0 + 1,
        height: y1 - y0 + 1,
    }
}

/// How the primary image is coded.
#[derive(Debug, Clone)]
pub enum Layout {
    /// A single coded item.
    Single(Range<usize>),
    /// A grid of equally sized tiles (row-major), cropped to the output size.
    Grid {
        /// Rows.
        rows: u32,
        /// Columns.
        cols: u32,
        /// Data of each tile item.
        tiles: Vec<Range<usize>>,
    },
}

/// The primary image of a HEIF file.
#[derive(Debug, Clone)]
pub struct HeifImage {
    /// Codec of the (tile) items.
    pub codec: Codec,
    /// `hvcC`/`av1C` payload of the coded item (first tile for grids).
    pub config: Vec<u8>,
    /// Coded data.
    pub layout: Layout,
    /// `ispe` of the primary item (output size before transformations).
    pub width: u32,
    /// See `width`.
    pub height: u32,
    /// Tile size (`ispe` of a tile) for grids; equal to `width`/`height` otherwise.
    pub tile_width: u32,
    /// See `tile_width`.
    pub tile_height: u32,
    /// Transformations in association order.
    pub transforms: Vec<Transform>,
    /// Clean aperture (`clap`) in stored pixel coordinates: the part of the decoded
    /// `width × height` image that is shown. Applied before `transforms` (a `clap`
    /// associated after a transformation is mapped back through it).
    pub crop: Option<Rect>,
    /// ICC profile from `colr` (`prof`/`rICC`).
    pub icc: Option<Vec<u8>>,
    /// `colr` of type `nclx`.
    pub nclx: Option<Nclx>,
    /// TIFF-structured EXIF block of the item describing the primary image.
    pub exif: Option<Vec<u8>>,
    /// XMP packet describing the primary image.
    pub xmp: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
struct Item {
    id: u32,
    typ: [u8; 4],
    content_type: Vec<u8>,
    data: Option<Vec<Range<usize>>>,
    props: Vec<u16>,
}

#[derive(Debug, Clone)]
enum Prop {
    Ispe(u32, u32),
    Config(Vec<u8>),
    Transform(Transform),
    Clap(Clap),
    Icc(Vec<u8>),
    Nclx(Nclx),
    Other,
}

/// Parses the primary image of a HEIF/AVIF file held in memory.
pub fn parse(data: &[u8]) -> Option<HeifImage> {
    let top = boxes(data, 0..data.len());
    let meta = top.iter().find(|b| &b.typ == b"meta")?;
    let mut r = Rd::new(data.get(meta.body.clone())?);
    r.full()?;
    let children = boxes(data, meta.body.start + 4..meta.body.end);
    let child = |t: &[u8; 4]| children.iter().find(|b| &b.typ == t);

    let primary = {
        let b = child(b"pitm")?;
        let mut r = Rd::new(&data[b.body.clone()]);
        let (v, _) = r.full()?;
        if v == 0 {
            u32::from(r.u16()?)
        } else {
            r.u32()?
        }
    };

    let mut items: Vec<Item> = Vec::new();
    if let Some(b) = child(b"iinf") {
        let mut r = Rd::new(&data[b.body.clone()]);
        let (v, _) = r.full()?;
        let _count = if v == 0 {
            u32::from(r.u16()?)
        } else {
            r.u32()?
        };
        let start = b.body.start + r.p;
        for infe in boxes(data, start..b.body.end).into_iter().take(MAX_ITEMS) {
            if &infe.typ != b"infe" {
                continue;
            }
            let mut r = Rd::new(&data[infe.body.clone()]);
            let Some((v, _)) = r.full() else { continue };
            if v < 2 {
                continue;
            }
            let id = if v == 2 {
                r.u16().map(u32::from)
            } else {
                r.u32()
            };
            let (Some(id), Some(_prot), Some(t)) = (id, r.u16(), r.bytes(4)) else {
                continue;
            };
            let mut typ = [0u8; 4];
            typ.copy_from_slice(t);
            let _name = r.cstr();
            let content_type = if &typ == b"mime" {
                r.cstr().map(<[u8]>::to_vec).unwrap_or_default()
            } else {
                Vec::new()
            };
            items.push(Item {
                id,
                typ,
                content_type,
                ..Item::default()
            });
        }
    }

    let idat = child(b"idat").map(|b| b.body.clone());
    if let Some(b) = child(b"iloc") {
        parse_iloc(data, b.body.clone(), idat, &mut items);
    }

    let mut props: Vec<Prop> = Vec::new();
    if let Some(iprp) = child(b"iprp") {
        let iprp_children = boxes(data, iprp.body.clone());
        if let Some(ipco) = iprp_children.iter().find(|b| &b.typ == b"ipco") {
            for p in boxes(data, ipco.body.clone()) {
                props.push(parse_prop(data, &p));
            }
        }
        for ipma in iprp_children.iter().filter(|b| &b.typ == b"ipma") {
            parse_ipma(&data[ipma.body.clone()], &mut items);
        }
    }

    // References: dimg (grid → tiles), cdsc (metadata → image).
    let mut dimg: Vec<(u32, Vec<u32>)> = Vec::new();
    let mut cdsc: Vec<(u32, Vec<u32>)> = Vec::new();
    if let Some(b) = child(b"iref") {
        let mut r = Rd::new(&data[b.body.clone()]);
        let (v, _) = r.full()?;
        for rb in boxes(data, b.body.start + 4..b.body.end) {
            let mut r = Rd::new(&data[rb.body.clone()]);
            let id = |r: &mut Rd<'_>| {
                if v == 0 {
                    r.u16().map(u32::from)
                } else {
                    r.u32()
                }
            };
            let (Some(from), Some(n)) = (id(&mut r), r.u16()) else {
                continue;
            };
            let to: Vec<u32> = (0..n).map_while(|_| id(&mut r)).collect();
            match &rb.typ {
                b"dimg" => dimg.push((from, to)),
                b"cdsc" => cdsc.push((from, to)),
                _ => {}
            }
        }
    }

    let find = |id: u32| items.iter().find(|i| i.id == id);
    let item_props = |it: &Item| -> Vec<&Prop> {
        it.props
            .iter()
            .filter_map(|&ix| props.get(usize::from(ix).checked_sub(1)?))
            .collect()
    };
    let ispe = |it: &Item| {
        item_props(it).into_iter().find_map(|p| match p {
            Prop::Ispe(w, h) => Some((*w, *h)),
            _ => None,
        })
    };
    let config = |it: &Item| {
        item_props(it).into_iter().find_map(|p| match p {
            Prop::Config(c) => Some(c.clone()),
            _ => None,
        })
    };
    let item_data = |it: &Item| -> Option<Range<usize>> {
        // Only single-extent items are used directly; multi-extent items are rare
        // for image data and rejected.
        match it.data.as_deref()? {
            [r] => Some(r.clone()),
            _ => None,
        }
    };

    let prim = find(primary)?;
    let codec_of = |t: &[u8; 4]| match t {
        b"hvc1" => Some(Codec::Hevc),
        b"av01" => Some(Codec::Av1),
        _ => None,
    };
    let (width, height) = ispe(prim)?;
    let mut grid_first_tile: Option<&Item> = None;
    let (codec, cfg, layout, tile_w, tile_h) = if &prim.typ == b"grid" {
        let grid = read_item_bytes(data, prim)?;
        let mut r = Rd::new(&grid);
        let _version = r.u8()?;
        let flags = r.u8()?;
        let rows = u32::from(r.u8()?) + 1;
        let cols = u32::from(r.u8()?) + 1;
        let tile_ids = &dimg.iter().find(|(f, _)| *f == primary)?.1;
        if tile_ids.len() != (rows * cols) as usize {
            return None;
        }
        let _out = if flags & 1 == 1 {
            (r.u32()?, r.u32()?)
        } else {
            (u32::from(r.u16()?), u32::from(r.u16()?))
        };
        let tiles: Vec<&Item> = tile_ids.iter().map(|&id| find(id)).collect::<Option<_>>()?;
        let first = *tiles.first()?;
        grid_first_tile = Some(first);
        let codec = codec_of(&first.typ)?;
        let (tw, th) = ispe(first)?;
        let ranges = tiles
            .iter()
            .map(|t| item_data(t))
            .collect::<Option<Vec<_>>>()?;
        (
            codec,
            config(first)?,
            Layout::Grid {
                rows,
                cols,
                tiles: ranges,
            },
            tw,
            th,
        )
    } else {
        let codec = codec_of(&prim.typ)?;
        (
            codec,
            config(prim)?,
            Layout::Single(item_data(prim)?),
            width,
            height,
        )
    };

    let mut transforms = Vec::new();
    let mut crop: Option<Rect> = None;
    // Size of the image as transformed so far (after any crop).
    let (mut cur_w, mut cur_h) = (width, height);
    let mut icc = None;
    let mut nclx = None;
    // Only the first `irot`, `imir` and `clap` count (libheif refuses an item with
    // repeats); this also keeps the work linear in the number of associations.
    let (mut seen_rot, mut seen_mir, mut seen_clap) = (false, false, false);
    for p in item_props(prim) {
        match p {
            Prop::Transform(t) => {
                let seen = match t {
                    Transform::Rotate(_) => &mut seen_rot,
                    Transform::Mirror(_) => &mut seen_mir,
                };
                if std::mem::replace(seen, true) {
                    continue;
                }
                transforms.push(*t);
                if let Transform::Rotate(n) = t
                    && n % 2 == 1
                {
                    (cur_w, cur_h) = (cur_h, cur_w);
                }
            }
            Prop::Clap(c) => {
                if std::mem::replace(&mut seen_clap, true) {
                    continue;
                }
                if let Some(r) = c.rect(cur_w, cur_h) {
                    let base = crop.unwrap_or(Rect {
                        x: 0,
                        y: 0,
                        width,
                        height,
                    });
                    let s = unmap_rect(r, &transforms, base.width, base.height);
                    crop = Some(Rect {
                        x: base.x + s.x,
                        y: base.y + s.y,
                        width: s.width,
                        height: s.height,
                    });
                    (cur_w, cur_h) = (r.width, r.height);
                }
            }
            Prop::Icc(b) => icc = Some(b.clone()),
            Prop::Nclx(n) => nclx = Some(*n),
            _ => {}
        }
    }
    // A grid without its own `colr` takes the colour description of its tiles (older
    // iPhones attach the Display P3 profile to the tiles only), as libheif does.
    if let Some(first) = &grid_first_tile {
        for p in item_props(first) {
            match p {
                Prop::Icc(b) if icc.is_none() => icc = Some(b.clone()),
                Prop::Nclx(n) if nclx.is_none() => nclx = Some(*n),
                _ => {}
            }
        }
    }

    let mut exif = None;
    let mut xmp = None;
    for (from, to) in &cdsc {
        if !to.contains(&primary) {
            continue;
        }
        let Some(it) = find(*from) else { continue };
        if &it.typ == b"Exif" && exif.is_none() {
            exif = read_item_bytes(data, it).and_then(|b| exif_payload(&b));
        } else if &it.typ == b"mime"
            && it.content_type.starts_with(b"application/rdf+xml")
            && xmp.is_none()
        {
            xmp = read_item_bytes(data, it);
        }
    }

    Some(HeifImage {
        codec,
        config: cfg,
        layout,
        width,
        height,
        tile_width: tile_w,
        tile_height: tile_h,
        transforms,
        crop,
        icc,
        nclx,
        exif,
        xmp,
    })
}

fn read_item_bytes(data: &[u8], it: &Item) -> Option<Vec<u8>> {
    let extents = it.data.as_deref()?;
    // Extents may overlap or repeat: an item larger than the whole file is not real
    // and would only amplify the allocation.
    let total = extents
        .iter()
        .try_fold(0usize, |acc, r| acc.checked_add(r.len()))?;
    if total > data.len() {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    for r in extents {
        out.extend_from_slice(data.get(r.clone())?);
    }
    Some(out)
}

/// Exif item payload: a 4-byte offset to the TIFF header, then the data.
fn exif_payload(b: &[u8]) -> Option<Vec<u8>> {
    let off = u32::from_be_bytes(b.get(0..4)?.try_into().ok()?) as usize;
    let tiff = b.get(4usize.checked_add(off)?..)?;
    Some(tiff.to_vec())
}

fn parse_iloc(data: &[u8], body: Range<usize>, idat: Option<Range<usize>>, items: &mut [Item]) {
    let parse = || -> Option<()> {
        let mut r = Rd::new(data.get(body)?);
        let (v, _) = r.full()?;
        let a = r.u8()?;
        let b = r.u8()?;
        let (off_size, len_size, base_size) = (a >> 4, a & 15, b >> 4);
        let idx_size = if v == 1 || v == 2 { b & 15 } else { 0 };
        let count = if v < 2 { u32::from(r.u16()?) } else { r.u32()? };
        for _ in 0..count.min(MAX_ITEMS as u32) {
            let id = if v < 2 { u32::from(r.u16()?) } else { r.u32()? };
            let method = if v == 1 || v == 2 { r.u16()? & 15 } else { 0 };
            let _dref = r.u16()?;
            let base = r.uint(base_size)?;
            let n = r.u16()?;
            let mut ranges = Vec::new();
            for _ in 0..n {
                if idx_size > 0 {
                    r.uint(idx_size)?;
                }
                let off = r.uint(off_size)?;
                let len = r.uint(len_size)?;
                if ranges.len() < MAX_EXTENTS {
                    ranges.push((off, len));
                }
            }
            let Some(item) = items.iter_mut().find(|i| i.id == id) else {
                continue;
            };
            let resolved = ranges
                .into_iter()
                .map(|(off, len)| {
                    let (origin, limit) = match method {
                        0 => (0usize, data.len()),
                        1 => {
                            let r = idat.clone()?;
                            (r.start, r.end)
                        }
                        _ => return None,
                    };
                    let start =
                        origin.checked_add(usize::try_from(base.checked_add(off)?).ok()?)?;
                    // len 0 = to the end of the file (method 0 only).
                    let end = if len == 0 {
                        limit
                    } else {
                        start.checked_add(usize::try_from(len).ok()?)?
                    };
                    (end <= limit && start <= end).then_some(start..end)
                })
                .collect::<Option<Vec<_>>>();
            item.data = resolved;
        }
        Some(())
    };
    let _ = parse();
}

fn parse_ipma(body: &[u8], items: &mut [Item]) {
    let mut r = Rd::new(body);
    let Some((v, flags)) = r.full() else { return };
    let Some(count) = r.u32() else { return };
    for _ in 0..count.min(MAX_ITEMS as u32) {
        let id = if v < 1 {
            r.u16().map(u32::from)
        } else {
            r.u32()
        };
        let (Some(id), Some(n)) = (id, r.u8()) else {
            return;
        };
        let mut assoc = Vec::new();
        for _ in 0..n {
            let ix = if flags & 1 == 1 {
                r.u16().map(|x| x & 0x7fff)
            } else {
                r.u8().map(|x| u16::from(x & 0x7f))
            };
            let Some(ix) = ix else { return };
            assoc.push(ix);
        }
        if let Some(item) = items.iter_mut().find(|i| i.id == id) {
            item.props.extend(assoc);
        }
    }
}

fn parse_prop(data: &[u8], b: &BoxRef) -> Prop {
    let body = &data[b.body.clone()];
    let mut r = Rd::new(body);
    let p = match &b.typ {
        b"ispe" => (|| {
            r.full()?;
            Some(Prop::Ispe(r.u32()?, r.u32()?))
        })(),
        b"hvcC" | b"av1C" => Some(Prop::Config(body.to_vec())),
        b"irot" => r.u8().map(|a| Prop::Transform(Transform::Rotate(a & 3))),
        // mode 0: top↔bottom (see `Transform::Mirror`).
        b"imir" => r
            .u8()
            .map(|a| Prop::Transform(Transform::Mirror(a & 1 == 0))),
        b"clap" => (|| {
            let width = (r.u32()?, r.u32()?);
            let height = (r.u32()?, r.u32()?);
            let horiz_off = (r.i32()?, r.u32()?);
            let vert_off = (r.i32()?, r.u32()?);
            Some(Prop::Clap(Clap {
                width,
                height,
                horiz_off,
                vert_off,
            }))
        })(),
        b"colr" => (|| {
            let t = r.bytes(4)?;
            match t {
                b"nclx" => {
                    let primaries = r.u16()?;
                    let transfer = r.u16()?;
                    let matrix = r.u16()?;
                    let full_range = r.u8()? & 0x80 != 0;
                    Some(Prop::Nclx(Nclx {
                        primaries,
                        transfer,
                        matrix,
                        full_range,
                    }))
                }
                b"prof" | b"rICC" => Some(Prop::Icc(body[4..].to_vec())),
                _ => None,
            }
        })(),
        _ => None,
    };
    p.unwrap_or(Prop::Other)
}

/// Converts an `hvcC` record plus length-prefixed NAL units into an Annex-B stream.
pub fn hevc_annexb(config: &[u8], samples: &[&[u8]]) -> Option<Vec<u8>> {
    let mut r = Rd::new(config);
    r.bytes(21)?;
    let len_size = usize::from(r.u8()? & 3) + 1;
    let arrays = r.u8()?;
    let mut out = Vec::new();
    for _ in 0..arrays {
        r.u8()?;
        let n = r.u16()?;
        for _ in 0..n {
            let l = usize::from(r.u16()?);
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(r.bytes(l)?);
        }
    }
    for s in samples {
        let mut p = 0usize;
        while p < s.len() {
            let lb = s.get(p..p + len_size)?;
            let l = lb.iter().fold(0usize, |a, b| (a << 8) | usize::from(*b));
            p += len_size;
            let nal = s.get(p..p.checked_add(l)?)?;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
            p += l;
        }
    }
    Some(out)
}

/// Builds a low-overhead OBU stream (`ffmpeg -f obu`) from `av1C` and item data:
/// each sample is prefixed with a temporal delimiter.
pub fn av1_obu_stream(config: &[u8], samples: &[&[u8]]) -> Option<Vec<u8>> {
    let config_obus = config.get(4..)?;
    let mut out = Vec::new();
    for (i, s) in samples.iter().enumerate() {
        out.extend_from_slice(&[0x12, 0x00]);
        if i == 0 {
            out.extend_from_slice(config_obus);
        }
        out.extend_from_slice(s);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_aperture_is_rounded_like_libheif() {
        // Link-U `kimono.crop.avif`: 722×1024, clean 385×330 at offsets 207/2, −616/2.
        let c = Clap {
            width: (385, 1),
            height: (330, 1),
            horiz_off: (207, 2),
            vert_off: (-616, 2),
        };
        assert_eq!(
            c.rect(722, 1024),
            Some(Rect {
                x: 272,
                y: 39,
                width: 385,
                height: 330
            })
        );
        // Centred with a half-pixel start (1.5): left truncates, top rounds up.
        assert_eq!(clap_span((2, 1), (0, 1), 5, false), Some((1, 2)));
        assert_eq!(clap_span((2, 1), (0, 1), 5, true), Some((2, 3)));
        // Fractional clean size 3.5: start ⌊2.25⌋ = 2, end round(2 + 2.5) = 5.
        assert_eq!(clap_span((7, 2), (0, 1), 8, false), Some((2, 5)));
        // Negative fractional start (−1.5 → −1, end round(2) = 2), then clamped.
        assert_eq!(clap_span((4, 1), (-3, 2), 4, false), Some((0, 2)));
        // Larger than the image: clamped; zero denominators: ignored.
        assert_eq!(clap_span((10, 1), (0, 1), 4, false), Some((0, 3)));
        assert_eq!(clap_span((2, 0), (0, 1), 4, false), None);
        assert_eq!(clap_span((2, 1), (0, 0), 4, false), None);
        // Entirely outside.
        assert_eq!(clap_span((2, 1), (100, 1), 4, false), None);
    }

    #[test]
    fn rectangles_map_back_through_transforms() {
        let px = |x, y| Rect {
            x,
            y,
            width: 1,
            height: 1,
        };
        // 4×2 image. One anticlockwise turn moves stored (3, 0) to (0, 0).
        assert_eq!(
            unmap_rect(px(0, 0), &[Transform::Rotate(1)], 4, 2),
            px(3, 0)
        );
        // Three turns move stored (0, 0) to (1, 0).
        assert_eq!(
            unmap_rect(px(1, 0), &[Transform::Rotate(3)], 4, 2),
            px(0, 0)
        );
        assert_eq!(
            unmap_rect(px(1, 0), &[Transform::Mirror(true)], 4, 2),
            px(1, 1)
        );
        assert_eq!(
            unmap_rect(px(1, 0), &[Transform::Mirror(false)], 4, 2),
            px(2, 0)
        );
        // Rotate then mirror top↔bottom: stored (3, 1) → (1, 0) → (1, 3).
        assert_eq!(
            unmap_rect(
                px(1, 3),
                &[Transform::Rotate(1), Transform::Mirror(true)],
                4,
                2
            ),
            px(3, 1)
        );
        // A 2×1 rectangle after a quarter turn is 1×2 before it.
        let r = Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 1,
        };
        assert_eq!(
            unmap_rect(r, &[Transform::Rotate(1)], 4, 2),
            Rect {
                x: 3,
                y: 0,
                width: 1,
                height: 2
            }
        );
    }

    #[test]
    fn repeated_extents_cannot_exceed_the_file() {
        let data = vec![7u8; 100];
        let item = |n: usize| Item {
            data: Some(vec![0..60; n]),
            ..Item::default()
        };
        assert_eq!(read_item_bytes(&data, &item(1)).map(|v| v.len()), Some(60));
        assert_eq!(read_item_bytes(&data, &item(2)), None);
    }

    #[test]
    fn garbage_never_panics() {
        let mut x = 0x1234_5678_9abc_def0u64;
        for len in 0..512 {
            let mut d = vec![0u8; len];
            for b in &mut d {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *b = x as u8;
            }
            if len > 12 {
                d[4..8].copy_from_slice(b"meta");
            }
            let _ = parse(&d);
            let _ = hevc_annexb(&d, &[&d]);
        }
    }
}
