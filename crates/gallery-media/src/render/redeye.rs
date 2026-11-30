//! Red-eye reduction: Shotwell 0.30.14's `Photo.do_redeye` / `red_reduce_pixel`
//! (`src/Photo.vala`).
//!
//! Inside the "effect extent" of a circle every pixel's red channel becomes
//! `(green + blue) / 2` (integer division); green and blue are never changed, so the
//! operation is idempotent per pixel and several circles act on the union of their
//! extents, in any order.
//!
//! The extent is Shotwell's scanline shape, reproduced exactly: for row offset `k`
//! from the top of the bounding square the horizontal inset is
//! `r - (int)(r·cos(asin((r - k) / r)) + 0.5)`. The upper half walks rows
//! `max(cy - r, 0) ..= min(cy, h - 1)` with `k` starting at 0 *on the first visited
//! row* — when the circle is cut by the top edge Shotwell therefore draws the circle's
//! top cap at the edge instead of its middle; this quirk is kept. The lower half walks
//! rows `cy ..= cy + r` with `k` running from `r` down to 0.
//!
//! Unlike Shotwell (which allocates `radius + 1` insets and walks every row of the
//! circle), insets are computed on demand and only rows and columns inside the image
//! are visited, so any radius is safe in time and memory.

use image::RgbImage;

/// One circle in the pixel coordinates of the image it is applied to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Circle {
    /// Centre column.
    pub cx: i64,
    /// Centre row.
    pub cy: i64,
    /// Radius, at least 1.
    pub r: i64,
}

impl Circle {
    /// Inset of row offset `k` (`x_insets_first_quadrant[k]`), `0 <= k <= r`.
    fn inset(&self, k: i64) -> i64 {
        let r = self.r as f64;
        // `for (double y = r; y >= 0.0; y -= 1.0)`: the k-th value is exactly r - k.
        let y = r - k as f64;
        let theta = (y / r).asin();
        let x = ((r * theta.cos()) + 0.5) as i64;
        self.r - x
    }

    /// Pushes the column spans this circle covers on row `y` of an image `h` rows high
    /// (at most two: the upper and the lower half both visit row `cy`).
    fn spans(&self, y: i64, h: i64, out: &mut Vec<(i64, i64)>) {
        let x_bounds_min = self.cx - self.r;
        let x_bounds_max = self.cx + self.r;
        // Upper half: rows ymin..=ymax, inset index y - ymin.
        let ymin = (self.cy - self.r).max(0);
        let ymax = self.cy.min(h - 1);
        if y >= ymin && y <= ymax {
            let k = y - ymin;
            let inset = self.inset(k);
            out.push((x_bounds_min + inset, x_bounds_max - inset));
        }
        // Lower half: rows cy..=cy + r, inset index r - (y - cy).
        if y >= self.cy && y - self.cy <= self.r {
            let inset = self.inset(self.r - (y - self.cy));
            out.push((x_bounds_min + inset, x_bounds_max - inset));
        }
    }
}

/// Applies every circle to `img`.
pub(crate) fn apply(img: &mut RgbImage, circles: &[Circle]) {
    let (w, h) = (i64::from(img.width()), i64::from(img.height()));
    if w == 0 || h == 0 {
        return;
    }
    let mut circles: Vec<Circle> = circles.iter().copied().filter(|c| c.r >= 1).collect();
    circles.sort_unstable_by_key(|c| (c.cy, c.cx, c.r));
    circles.dedup();
    if circles.is_empty() {
        return;
    }
    // Rows any circle can touch.
    let top = circles
        .iter()
        .map(|c| (c.cy - c.r).max(0))
        .min()
        .unwrap_or(0)
        .max(0);
    let bottom = circles
        .iter()
        .map(|c| c.cy.saturating_add(c.r))
        .max()
        .unwrap_or(-1)
        .min(h - 1);
    let row_bytes = w as usize * 3;
    let mut spans: Vec<(i64, i64)> = Vec::with_capacity(circles.len() * 2);
    let buf: &mut [u8] = img;
    for y in top..=bottom {
        spans.clear();
        for c in &circles {
            c.spans(y, h, &mut spans);
        }
        if spans.is_empty() {
            continue;
        }
        spans.sort_unstable();
        let row = &mut buf[y as usize * row_bytes..(y as usize + 1) * row_bytes];
        let mut done_to = -1i64; // last column already reduced on this row
        for &(x0, x1) in &spans {
            let x0 = x0.max(0).max(done_to + 1);
            let x1 = x1.min(w - 1);
            if x0 > x1 {
                continue;
            }
            for px in row[x0 as usize * 3..(x1 as usize + 1) * 3]
                .as_chunks_mut::<3>()
                .0
            {
                px[0] = ((u16::from(px[1]) + u16::from(px[2])) / 2) as u8;
            }
            done_to = x1;
        }
    }
}
