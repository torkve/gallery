//! Edit rendering (DESIGN.md §4.3, §6): Shotwell 0.30.14's pipeline over
//! [`gallery_types::edits::Edits`].
//!
//! The order is Shotwell's (`Photo.get_pixbuf_with_options`): red-eye → straighten →
//! crop → orientation → (scaling) → colour adjustments. Geometry is stored in pixels of
//! the unrotated master ([`Edits::basis`]); when the pixels being rendered have another
//! size (an embedded RAW preview, or a source downscaled for small outputs) every
//! coordinate is scaled by `source / basis` — for the crop by the ratio of the
//! straightened canvases — so all sizes show the same framing. Colour adjustments run
//! last, on the final pixels, as in Shotwell: [`Prepared::finish`] is applied after a
//! derivative has been resized.
//!
//! Per operation:
//!
//! * red-eye — [`redeye`], Shotwell's scanline extent and `R = (G + B) / 2`;
//! * straighten — [`straighten`], `rotate_arb` with cairo/pixman's exact fixed-point
//!   Catmull–Rom sampling onto the enlarged black canvas (no automatic crop: Shotwell's
//!   straighten tool stores the inscribed crop as an ordinary crop);
//! * crop — inclusive bounds, clamped as Shotwell clamps them (at least 2 × 2 pixels);
//! * orientation — mirror, then quarter turns ([`apply_orientation`]);
//! * colour — [`adjust::ColorTransform`], the composed `PixelTransformer`;
//! * auto-enhance — [`enhance::enhance`] computes Shotwell's suggested adjustments.

pub mod adjust;
pub mod enhance;
mod pixbuf_scale;
mod redeye;
#[cfg(test)]
mod shotwell_ref;
mod straighten;
#[cfg(test)]
mod tests;

use gallery_types::edits::{Dimensions, Edits};
use gallery_types::media::Orientation;
use image::RgbImage;
use image::imageops;

pub use adjust::ColorTransform;

use crate::decode::Decoded;
use crate::error::{MediaError, Result};

/// A fully rendered image.
#[derive(Debug)]
pub struct Rendered {
    /// Display-ready pixels.
    pub image: RgbImage,
    /// The orientation that was applied.
    pub orientation: Orientation,
}

/// How [`prepare`] may trade resolution for speed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenderOptions {
    /// Longest edge of the largest image that will be made from the result. When the
    /// edited image would be more than ⁸⁄₃ of that, the source is first downscaled so
    /// it comes out at twice that (geometry is scaled with it). `None` renders at the
    /// source resolution (except for the straighten bound described at [`render`]).
    pub max_output_edge: Option<u32>,
    /// Also keep the oriented but otherwise unedited image ([`Prepared::unedited`]).
    pub keep_unedited: bool,
}

/// The geometric part of a render, before colour adjustments.
#[derive(Debug)]
pub struct Prepared {
    /// Red-eye, straighten, crop and orientation applied.
    pub image: RgbImage,
    /// The orientation that was applied.
    pub orientation: Orientation,
    /// Colour adjustments still to apply (after any resize), `None` when there are
    /// none or they are the identity.
    pub color: Option<ColorTransform>,
    /// The decoded image with only the orientation applied, when requested and
    /// different from `image` (`None` means `image` is that picture, before colour).
    pub unedited: Option<RgbImage>,
    /// Width and height the edited image has at the decoded resolution (equal to
    /// `image`'s unless the source was downscaled first: for small outputs, or because
    /// a straightened window larger than the source is rendered at the source's pixel
    /// count).
    pub full_size: (u32, u32),
}

impl Prepared {
    /// Applies the colour adjustments to `img`, which is [`Prepared::image`] or a
    /// resized copy of it.
    pub fn finish(&self, img: &mut RgbImage) {
        if let Some(c) = &self.color {
            c.apply(img);
        }
    }
}

/// Applies `edits` (when given) to a decoded image at its full resolution, colour
/// adjustments included. Exception: a straightened window with more pixels than the
/// decoded image (a straighten without a tight crop) is rendered at the decoded pixel
/// count, so memory stays bounded by the decoder's pixel cap.
pub fn render(decoded: Decoded, edits: Option<&Edits>) -> Result<Rendered> {
    let mut p = prepare(decoded, edits, RenderOptions::default())?;
    let mut image = std::mem::take(&mut p.image);
    p.finish(&mut image);
    Ok(Rendered {
        image,
        orientation: p.orientation,
    })
}

/// Validates `edits` and applies everything except the colour adjustments.
pub fn prepare(decoded: Decoded, edits: Option<&Edits>, opts: RenderOptions) -> Result<Prepared> {
    if let Some(e) = edits {
        e.validate()
            .map_err(|err| MediaError::Invalid(format!("edits: {err}")))?;
    }
    let orientation = edits
        .and_then(|e| e.orientation)
        .unwrap_or(decoded.orientation);
    let mut img = decoded.image;
    // Without pixel-moving edits `image` itself is the unedited (pre-colour) picture.
    let moves_pixels = edits.is_some_and(|e| {
        !e.redeye.is_empty() || e.crop.is_some() || e.straighten_deg.is_some_and(|a| a != 0.0)
    });
    let unedited =
        (opts.keep_unedited && moves_pixels).then(|| apply_orientation(img.clone(), orientation));
    let Some(e) = edits else {
        let image = apply_orientation(img, orientation);
        return Ok(Prepared {
            full_size: image.dimensions(),
            image,
            orientation,
            color: None,
            unedited,
        });
    };
    if img.width() == 0 || img.height() == 0 {
        return Err(MediaError::Invalid("empty image".into()));
    }
    let basis = e.basis.unwrap_or(Dimensions {
        width: img.width(),
        height: img.height(),
    });
    let geo = Geometry::new(basis, e);

    // 1. Red-eye, at the decoded resolution (cheap: only the circles are touched).
    if !e.redeye.is_empty() {
        let circles = geo.circles(e, img.dimensions());
        redeye::apply(&mut img, &circles);
    }

    // Size of the result at the decoded resolution.
    let full = geo.window(img.dimensions());
    let full_size = if orientation.swaps_dimensions() {
        (full.h, full.w)
    } else {
        (full.w, full.h)
    };

    // Optional early downscale (small outputs, cairo's size limit).
    // (Not when `image` doubles as the full-resolution unedited picture.)
    let max_edge = if opts.keep_unedited && !moves_pixels {
        None
    } else {
        opts.max_output_edge
    };
    img = geo.prescale(img, max_edge)?;

    // 2. Straighten and 3. crop.
    img = geo.straighten_and_crop(img)?;

    // 4. Orientation.
    let image = apply_orientation(img, orientation);

    // 5. Colour adjustments (deferred to `finish`).
    let color = e
        .adjustments
        .as_ref()
        .map(ColorTransform::new)
        .filter(|c| !c.is_identity());
    Ok(Prepared {
        image,
        orientation,
        color,
        unedited,
        full_size,
    })
}

/// Validates `edits` and returns the displayed size the edited image has for a decoded
/// source of `source` (unrotated) pixels stored with `file_orientation` —
/// [`Prepared::full_size`] without rendering.
pub fn edited_size(
    source: (u32, u32),
    file_orientation: Orientation,
    edits: &Edits,
) -> Result<(u32, u32)> {
    edits
        .validate()
        .map_err(|err| MediaError::Invalid(format!("edits: {err}")))?;
    let basis = edits.basis.unwrap_or(Dimensions {
        width: source.0.max(1),
        height: source.1.max(1),
    });
    let win = Geometry::new(basis, edits).window((source.0.max(1), source.1.max(1)));
    let swap = edits
        .orientation
        .unwrap_or(file_orientation)
        .swaps_dimensions();
    Ok(if swap { (win.h, win.w) } else { (win.w, win.h) })
}

/// The geometric edits of one document, in basis coordinates.
#[derive(Debug, Clone, Copy)]
struct Geometry {
    basis: Dimensions,
    /// Straighten angle in degrees, 0 for none.
    angle: f64,
    /// Basis-space canvas the crop refers to (the basis, or its straightened canvas).
    crop_space: Dimensions,
    /// Inclusive crop in `crop_space`.
    crop: Option<[i64; 4]>,
}

impl Geometry {
    fn new(basis: Dimensions, e: &Edits) -> Self {
        let basis = Dimensions {
            width: basis.width.max(1),
            height: basis.height.max(1),
        };
        let angle = e
            .straighten_deg
            .filter(|a| a.is_finite() && a.abs() <= 45.0)
            .unwrap_or(0.0);
        let crop_space = basis.straightened(angle);
        let crop = e.crop.map(|c| {
            [
                i64::from(c.left),
                i64::from(c.top),
                i64::from(c.right),
                i64::from(c.bottom),
            ]
        });
        Self {
            basis,
            angle,
            crop_space,
            crop,
        }
    }

    /// The red-eye circles scaled to an image of `size`.
    fn circles(&self, e: &Edits, size: (u32, u32)) -> Vec<redeye::Circle> {
        let sx = f64::from(size.0) / f64::from(self.basis.width);
        let sy = f64::from(size.1) / f64::from(self.basis.height);
        let sr = (sx + sy) / 2.0;
        let exact = size == (self.basis.width, self.basis.height);
        e.redeye
            .iter()
            .map(|r| {
                if exact {
                    redeye::Circle {
                        cx: i64::from(r.x),
                        cy: i64::from(r.y),
                        r: i64::from(r.radius),
                    }
                } else {
                    // Shotwell's scale_point: (int)(factor · p + 0.5).
                    redeye::Circle {
                        cx: round_scaled(f64::from(r.x), sx),
                        cy: round_scaled(f64::from(r.y), sy),
                        r: round_scaled(f64::from(r.radius), sr).max(1),
                    }
                }
            })
            .collect()
    }

    /// Size of the straighten canvas for a source of `size` (the source itself when
    /// there is no angle).
    fn canvas(&self, size: (u32, u32)) -> (u32, u32) {
        let c = Dimensions {
            width: size.0,
            height: size.1,
        }
        .straightened(self.angle);
        (c.width.max(1), c.height.max(1))
    }

    /// The part of the canvas that survives the crop, for a source of `size`.
    fn window(&self, size: (u32, u32)) -> straighten::Window {
        let (cw, ch) = self.canvas(size);
        match self.crop {
            Some(c) => self.crop_window(c, (cw, ch)),
            None => straighten::Window {
                x: 0,
                y: 0,
                w: cw,
                h: ch,
            },
        }
    }

    /// Downscales `img` so the edited result is at most about twice `max_edge` (when
    /// that saves at least a quarter per side) and, when straightening, every side fits
    /// cairo's limit of 32767 pixels and the edited window has no more pixels than
    /// `img` (or than [`MIN_AREA_BOUND`] for tiny images).
    fn prescale(&self, img: RgbImage, max_edge: Option<u32>) -> Result<RgbImage> {
        let (w, h) = img.dimensions();
        let (nw, nh) = self.prescaled_size((w, h), max_edge);
        if (nw, nh) == (w, h) {
            return Ok(img);
        }
        crate::resize::resize_exact(&img, nw, nh)
    }

    /// The size [`Geometry::prescale`] scales a `size` source to.
    fn prescaled_size(&self, size: (u32, u32), max_edge: Option<u32>) -> (u32, u32) {
        let (w, h) = size;
        let mut k = 1.0f64;
        if let Some(max_edge) = max_edge {
            let win = self.window((w, h));
            let long = f64::from(win.w.max(win.h));
            let wanted = 2.0 * f64::from(max_edge.max(1));
            if wanted / long < 0.75 {
                k = wanted / long;
            }
        }
        if self.angle != 0.0 {
            let long = f64::from(w.max(h));
            k = k.min(f64::from(straighten::MAX_SIDE) / long);
            // The edited image never has more pixels than the decoded one (which the
            // decoder's pixel cap bounds): a straighten without a tight crop would
            // otherwise render a canvas up to twice the source area.
            let win = self.window((w, h));
            let win_area = f64::from(win.w) * f64::from(win.h);
            let src_area = f64::from(w) * f64::from(h);
            if win_area > src_area {
                k = k.min((src_area / win_area).sqrt());
            }
        }
        if k >= 1.0 {
            return (w, h);
        }
        let scaled = |k: f64| {
            (
                ((f64::from(w) * k).floor() as u32).clamp(1, w),
                ((f64::from(h) * k).floor() as u32).clamp(1, h),
            )
        };
        let mut n = scaled(k);
        if self.angle != 0.0 {
            // Rounding of the scaled sides and of the canvas can overshoot the area
            // bound; shrink a little more until it holds.
            let bound = (u64::from(w) * u64::from(h)).max(MIN_AREA_BOUND);
            for _ in 0..64 {
                let win = self.window(n);
                if u64::from(win.w) * u64::from(win.h) <= bound || n == (1, 1) {
                    break;
                }
                k *= 0.97;
                n = scaled(k);
            }
        }
        n
    }

    /// Straightens `img` (when there is an angle) and applies the crop.
    fn straighten_and_crop(&self, img: RgbImage) -> Result<RgbImage> {
        let win = self.window(img.dimensions());
        if self.angle != 0.0 {
            let st = straighten::Straighten::new(img.width(), img.height(), self.angle)
                .ok_or_else(|| {
                    MediaError::Invalid(format!(
                        "cannot straighten a {}x{} image by {}°",
                        img.width(),
                        img.height(),
                        self.angle
                    ))
                })?;
            return Ok(st.render(&img, win));
        }
        if win.x == 0 && win.y == 0 && (win.w, win.h) == img.dimensions() {
            return Ok(img);
        }
        Ok(imageops::crop_imm(&img, win.x, win.y, win.w, win.h).to_image())
    }

    /// The crop scaled to a canvas of `canvas` pixels and clamped like Shotwell's
    /// `get_pixbuf_with_options` (`left ∈ [0, w-2]`, `right ∈ [left+1, w-1]`, same for
    /// rows), so at least 2 × 2 pixels; 1-pixel canvases keep their single pixel.
    fn crop_window(&self, [l, t, r, b]: [i64; 4], canvas: (u32, u32)) -> straighten::Window {
        let (w, h) = (i64::from(canvas.0), i64::from(canvas.1));
        let exact = canvas == (self.crop_space.width, self.crop_space.height);
        let (l, t, r, b) = if exact {
            (l, t, r, b)
        } else {
            let fx = canvas.0 as f64 / f64::from(self.crop_space.width.max(1));
            let fy = canvas.1 as f64 / f64::from(self.crop_space.height.max(1));
            (
                round_scaled(l as f64, fx),
                round_scaled(t as f64, fy),
                round_scaled((r + 1) as f64, fx) - 1,
                round_scaled((b + 1) as f64, fy) - 1,
            )
        };
        let (x0, x1) = clamp_span(l, r, w);
        let (y0, y1) = clamp_span(t, b, h);
        straighten::Window {
            x: x0 as u32,
            y: y0 as u32,
            w: (x1 - x0 + 1) as u32,
            h: (y1 - y0 + 1) as u32,
        }
    }
}

/// Below this many pixels the straightened window is not bounded by the source area
/// (a rotated 1-pixel-wide image always has a larger bounding box).
const MIN_AREA_BOUND: u64 = 4096;

/// Shotwell's crop clamp on one axis of length `len`: `lo.clamp(0, len - 2)`, then
/// `hi.clamp(lo + 1, len - 1)`; a 1-pixel axis yields `(0, 0)`.
fn clamp_span(lo: i64, hi: i64, len: i64) -> (i64, i64) {
    if len < 2 {
        return (0, 0);
    }
    let lo = lo.clamp(0, len - 2);
    let hi = hi.clamp(lo + 1, len - 1);
    (lo, hi)
}

/// `(int)(factor · v + 0.5)` (Shotwell's `scale_point`), saturating.
fn round_scaled(v: f64, factor: f64) -> i64 {
    let r = (factor * v + 0.5).floor();
    if r.is_finite() {
        r.clamp(i64::MIN as f64, i64::MAX as f64) as i64
    } else {
        0
    }
}

/// Transforms stored pixels for display: mirror horizontally (if the orientation is
/// mirrored), then rotate clockwise by the orientation's quarter turns.
pub fn apply_orientation(img: RgbImage, o: Orientation) -> RgbImage {
    let (mirrored, turns) = o.decompose();
    let img = if mirrored {
        imageops::flip_horizontal(&img)
    } else {
        img
    };
    match turns % 4 {
        1 => imageops::rotate90(&img),
        2 => imageops::rotate180(&img),
        3 => imageops::rotate270(&img),
        _ => img,
    }
}

/// Smallest image (in pixels) worth splitting over threads.
const PAR_MIN_PIXELS: usize = 1 << 18;
/// Most threads one operation uses.
const PAR_MAX_THREADS: usize = 8;

/// Runs `f` on every row of `img` (rows of `row_bytes` bytes), splitting the rows over
/// a few threads for large images.
fn par_rows(img: &mut RgbImage, row_bytes: usize, f: impl Fn(&mut [u8]) + Sync) {
    par_rows_indexed(img, row_bytes, |_, row| f(row));
}

/// Like [`par_rows`], with the row index.
fn par_rows_indexed(img: &mut RgbImage, row_bytes: usize, f: impl Fn(usize, &mut [u8]) + Sync) {
    let buf: &mut [u8] = img;
    if row_bytes == 0 || buf.is_empty() {
        return;
    }
    let rows = buf.len() / row_bytes;
    let threads = if buf.len() / 3 < PAR_MIN_PIXELS {
        1
    } else {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, PAR_MAX_THREADS)
            .min(rows)
    };
    let run = |first: usize, chunk: &mut [u8]| {
        for (i, row) in chunk.chunks_exact_mut(row_bytes).enumerate() {
            f(first + i, row);
        }
    };
    if threads <= 1 {
        run(0, buf);
        return;
    }
    // Bands of rows in a shared queue; the calling thread works too, so a thread that
    // cannot be created only costs parallelism.
    let band = rows.div_ceil(threads * 4).max(1);
    let queue: std::sync::Mutex<Vec<(usize, &mut [u8])>> = std::sync::Mutex::new(
        buf.chunks_mut(band * row_bytes)
            .enumerate()
            .map(|(i, c)| (i * band, c))
            .rev()
            .collect(),
    );
    let work = || {
        loop {
            let next = match queue.lock() {
                Ok(mut q) => q.pop(),
                Err(poisoned) => poisoned.into_inner().pop(),
            };
            match next {
                Some((first, chunk)) => run(first, chunk),
                None => break,
            }
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads {
            if std::thread::Builder::new().spawn_scoped(s, work).is_err() {
                break;
            }
        }
        work();
    });
}
