// Edit geometry (DESIGN.md §4.3) — pure functions, no DOM.
//
// Coordinate spaces, all continuous (pixel (i, j) covers [i, i+1) × [j, j+1)):
//
//   raw      the unrotated master, `basis` W × H (Edits.basis). Red-eye lives here.
//   canvas   the straightened canvas: the master rotated about its centre by θ
//            (positive = clockwise) onto its bounding box Ws × Hs =
//            round(W·cos|θ| + H·sin|θ|) × round(H·cos|θ| + W·sin|θ|). Without a
//            straighten it is `raw`. The crop lives here (inclusive integer bounds).
//   cropped  the crop window of the canvas, cw × ch (origin at the crop's top-left).
//   display  the cropped image with the orientation applied (what the user sees).
//
// The render order is red-eye → straighten → crop → orientation (→ colour), so
// raw → display = O · T(−left, −top) · S. The straighten matrix is exactly the one
// the server draws with (gallery-media render/straighten.rs, Shotwell's rotate_arb):
//   T(⌊Ws/2⌋, ⌊Hs/2⌋) · R(θ) · T(−⌊W/2⌋, −⌊H/2⌋)
// Orientation is Shotwell's / the server's decomposition: mirror left-right first,
// then quarter turns clockwise (gallery-types Orientation::decompose).
//
// Matrices are affine [a, b, c, d, e, f] in the CanvasRenderingContext2D order:
//   x' = a·x + c·y + e,   y' = b·x + d·y + f

/** Identity matrix. */
export const IDENTITY = Object.freeze([1, 0, 0, 1, 0, 0]);

/** A ∘ B: first B, then A. */
export function multiply(A, B) {
  return [
    A[0] * B[0] + A[2] * B[1],
    A[1] * B[0] + A[3] * B[1],
    A[0] * B[2] + A[2] * B[3],
    A[1] * B[2] + A[3] * B[3],
    A[0] * B[4] + A[2] * B[5] + A[4],
    A[1] * B[4] + A[3] * B[5] + A[5],
  ];
}

/** Composes matrices applied right to left: chain(A, B, C) = A ∘ B ∘ C. */
export function chain(...ms) {
  return ms.reduceRight((acc, m) => multiply(m, acc), IDENTITY);
}

/** Applies a matrix to a point → [x, y]. */
export function apply(m, x, y) {
  return [m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]];
}

/** Inverse matrix (throws on a singular one). */
export function invert(m) {
  const det = m[0] * m[3] - m[1] * m[2];
  if (!det || !Number.isFinite(det)) throw new RangeError('singular matrix');
  const [a, b, c, d, e, f] = m;
  return [d / det, -b / det, -c / det, a / det, (c * f - d * e) / det, (b * e - a * f) / det];
}

export function translate(tx, ty) {
  return [1, 0, 0, 1, tx, ty];
}

export function scale(sx, sy = sx) {
  return [sx, 0, 0, sy, 0, 0];
}

/** Rotation by `deg` degrees, clockwise on screen (y grows downwards). */
export function rotate(deg) {
  const r = (deg * Math.PI) / 180;
  const c = Math.cos(r);
  const s = Math.sin(r);
  return [c, s, -s, c, 0, 0];
}

// ---- orientation -----------------------------------------------------------------

const DECOMPOSE = { 1: [false, 0], 2: [true, 0], 3: [false, 2], 4: [true, 2], 5: [true, 3], 6: [false, 1], 7: [true, 1], 8: [false, 3] };

/** EXIF orientation 1…8 (anything else → 1). */
export function normOrientation(o) {
  const n = Number(o);
  return Number.isInteger(n) && n >= 1 && n <= 8 ? n : 1;
}

/** { mirrored, turns } of an orientation (mirror first, then quarter turns clockwise). */
export function decompose(o) {
  const [mirrored, turns] = DECOMPOSE[normOrientation(o)];
  return { mirrored, turns };
}

/** Inverse of decompose(). */
export function compose(mirrored, turns) {
  const t = ((turns % 4) + 4) % 4;
  for (const [o, [m, r]] of Object.entries(DECOMPOSE)) {
    if (m === !!mirrored && r === t) return Number(o);
  }
  return 1;
}

/** Whether the orientation swaps width and height. */
export function swapsDimensions(o) {
  return normOrientation(o) >= 5;
}

/** The displayed image turned a further 90° clockwise. */
export function rotateCw(o) {
  const { mirrored, turns } = decompose(o);
  return compose(mirrored, turns + 1);
}

/** The displayed image turned a further 90° counter-clockwise. */
export function rotateCcw(o) {
  const { mirrored, turns } = decompose(o);
  return compose(mirrored, turns + 3);
}

/** The displayed image mirrored left-right. */
export function flipHorizontal(o) {
  const { mirrored, turns } = decompose(o);
  return compose(!mirrored, (4 - turns) % 4);
}

/** The displayed image mirrored top-bottom. */
export function flipVertical(o) {
  const { mirrored, turns } = decompose(o);
  return compose(!mirrored, (6 - turns) % 4);
}

/** Dimensions after applying orientation `o` to a w × h image → [w', h']. */
export function orientedSize(o, w, h) {
  return swapsDimensions(o) ? [h, w] : [w, h];
}

/**
 * Matrix mapping a w × h image (continuous coordinates) onto the same image with
 * orientation `o` applied.
 */
export function orientationMatrix(o, w, h) {
  const { mirrored, turns } = decompose(o);
  let m = mirrored ? [-1, 0, 0, 1, w, 0] : IDENTITY.slice();
  let cw = w;
  let ch = h;
  for (let i = 0; i < turns; i++) {
    // Quarter turn clockwise of a cw × ch image: (x, y) → (ch − y, x).
    m = multiply([0, 1, -1, 0, ch, 0], m);
    [cw, ch] = [ch, cw];
  }
  return m;
}

// ---- straighten ------------------------------------------------------------------

/** Unrounded bounding box of a w × h rectangle rotated by `deg` (Shotwell compute_arb_rotated_size). */
export function rotatedBounds(w, h, deg) {
  const a = Math.abs((deg * Math.PI) / 180);
  const c = Math.cos(a);
  const s = Math.sin(a);
  return [w * c + h * s, h * c + w * s];
}

/** The straightened canvas of a W × H basis (gallery-types Dimensions::straightened). */
export function straightenedSize(W, H, deg) {
  if (!deg || !Number.isFinite(deg)) return [W, H];
  const [w, h] = rotatedBounds(W, H, deg);
  return [Math.max(0, Math.round(w)), Math.max(0, Math.round(h))];
}

/** raw → canvas for a straighten of `deg` degrees (identity for 0). */
export function straightenMatrix(W, H, deg) {
  if (!deg || !Number.isFinite(deg)) return IDENTITY.slice();
  const [Ws, Hs] = straightenedSize(W, H, deg);
  return chain(translate(Math.trunc(Ws / 2), Math.trunc(Hs / 2)), rotate(deg), translate(-Math.trunc(W / 2), -Math.trunc(H / 2)));
}

// ---- crop ------------------------------------------------------------------------

/** The full canvas as an inclusive crop box. */
export function fullCrop(Ws, Hs) {
  return { left: 0, top: 0, right: Math.max(0, Ws - 1), bottom: Math.max(0, Hs - 1) };
}

/** Width and height of an inclusive crop box. */
export function cropSize(c) {
  return [c.right - c.left + 1, c.bottom - c.top + 1];
}

/**
 * Converts a continuous rectangle {x, y, w, h} of the canvas to an inclusive integer
 * crop box clamped to the canvas, at least `min` × `min` pixels.
 */
export function rectToCrop(r, Ws, Hs, min = 2) {
  const clampI = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
  let left = clampI(Math.round(r.x), 0, Math.max(0, Ws - 1));
  let top = clampI(Math.round(r.y), 0, Math.max(0, Hs - 1));
  let right = clampI(Math.round(r.x + r.w) - 1, 0, Math.max(0, Ws - 1));
  let bottom = clampI(Math.round(r.y + r.h) - 1, 0, Math.max(0, Hs - 1));
  const m = Math.max(1, Math.min(min, Ws, Hs));
  if (right - left + 1 < m) {
    right = Math.min(Ws - 1, left + m - 1);
    left = Math.max(0, right - m + 1);
  }
  if (bottom - top + 1 < m) {
    bottom = Math.min(Hs - 1, top + m - 1);
    top = Math.max(0, bottom - m + 1);
  }
  return { left, top, right, bottom };
}

/** The continuous rectangle {x, y, w, h} an inclusive crop box covers. */
export function cropToRect(c) {
  return { x: c.left, y: c.top, w: c.right - c.left + 1, h: c.bottom - c.top + 1 };
}

// ---- the whole pipeline ------------------------------------------------------------

/**
 * The geometry of an edit document:
 *   { basis: {width, height}, straighten: deg, crop: box|null, orientation: 1…8 }
 * Returns the spaces' sizes and the matrices between them.
 */
export function pipeline(doc) {
  const W = doc.basis.width;
  const H = doc.basis.height;
  const deg = doc.straighten || 0;
  const [Ws, Hs] = straightenedSize(W, H, deg);
  const crop = doc.crop ?? fullCrop(Ws, Hs);
  const [cw, ch] = cropSize(crop);
  const o = normOrientation(doc.orientation);
  const [dw, dh] = orientedSize(o, cw, ch);
  const S = straightenMatrix(W, H, deg);
  const C = translate(-crop.left, -crop.top);
  const O = orientationMatrix(o, cw, ch);
  const rawToDisplay = chain(O, C, S);
  // The uncropped canvas, oriented (crop and straighten tools draw on it).
  const [fw, fh] = orientedSize(o, Ws, Hs);
  const Of = orientationMatrix(o, Ws, Hs);
  return {
    basis: [W, H],
    canvas: [Ws, Hs],
    crop,
    cropped: [cw, ch],
    display: [dw, dh],
    orientation: o,
    straighten: S,
    rawToDisplay,
    displayToRaw: invert(rawToDisplay),
    canvasToDisplay: chain(O, C),
    displayToCanvas: invert(chain(O, C)),
    // canvas → oriented full canvas (no crop)
    full: [fw, fh],
    canvasToFull: Of,
    fullToCanvas: invert(Of),
    rawToFull: chain(Of, S),
  };
}

/** Maps a rectangle through a matrix → its axis-aligned bounding rectangle. */
export function mapRect(m, r) {
  const pts = [apply(m, r.x, r.y), apply(m, r.x + r.w, r.y), apply(m, r.x, r.y + r.h), apply(m, r.x + r.w, r.y + r.h)];
  const xs = pts.map((p) => p[0]);
  const ys = pts.map((p) => p[1]);
  const x = Math.min(...xs);
  const y = Math.min(...ys);
  return { x, y, w: Math.max(...xs) - x, h: Math.max(...ys) - y };
}

// ---- straighten tool: the auto-inscribed crop (Shotwell StraightenTool) -------------

/**
 * The crop Shotwell's straighten tool stores for angle `deg`: the current crop's size
 * (in canvas pixels of its own angle) scaled down until the box, rotated back, fits in
 * the master, centred on the current crop's centre (nudged inside).
 *
 * @param {number} W @param {number} H  basis
 * @param {object|null} crop     current crop box (canvas of `fromDeg`), null = whole image
 * @param {number} fromDeg       current straighten angle
 * @param {number} deg           new angle
 * @returns {object} inclusive crop box on the canvas of `deg`
 */
export function inscribedCrop(W, H, crop, fromDeg, deg) {
  const c0 = crop ?? (fromDeg ? null : fullCrop(W, H));
  let cw;
  let chh;
  let center;
  if (c0) {
    [cw, chh] = cropSize(c0);
    const S0inv = invert(straightenMatrix(W, H, fromDeg));
    center = apply(S0inv, c0.left + cw / 2, c0.top + chh / 2);
  } else {
    // Straightened before without a crop (not something this client writes): the
    // master's own frame.
    cw = W;
    chh = H;
    center = [W / 2, H / 2];
  }
  const [bw, bh] = rotatedBounds(cw, chh, deg);
  const s = Math.min(1, W / bw, H / bh);
  const rx = (s * bw) / 2;
  const ry = (s * bh) / 2;
  const cx = Math.min(W - rx, Math.max(rx, center[0]));
  const cy = Math.min(H - ry, Math.max(ry, center[1]));
  const [Ws, Hs] = straightenedSize(W, H, deg);
  const [ncx, ncy] = apply(straightenMatrix(W, H, deg), cx, cy);
  const w = Math.max(2, Math.floor(s * cw));
  const h = Math.max(2, Math.floor(s * chh));
  return rectToCrop({ x: ncx - w / 2, y: ncy - h / 2, w, h }, Ws, Hs);
}

/**
 * The straighten angle (raw, degrees clockwise) that levels a line drawn on the
 * display from (x0, y0) to (x1, y1) — Shotwell's guide: the line is made horizontal
 * or vertical, whichever it is closer to. `current` is the angle in effect while the
 * line was drawn; a mirrored orientation reverses the sense of a raw rotation on
 * screen. Returns null for a click (line shorter than ~6 px on screen).
 */
export function levelAngle(x0, y0, x1, y1, current, orientation, minLength = 6) {
  const dx = x1 - x0;
  const dy = y1 - y0;
  if (dx * dx + dy * dy < minLength * minLength) return null;
  let delta;
  if (Math.abs(dy) > Math.abs(dx)) delta = (Math.atan(dx / dy) * 180) / Math.PI;
  else delta = (-Math.atan(dy / dx) * 180) / Math.PI;
  const sign = decompose(orientation).mirrored ? -1 : 1;
  return current + sign * delta;
}

// ---- face boxes ----------------------------------------------------------------------

/**
 * Maps a face box (fractions of the oriented, uncropped, unstraightened master — the
 * API's FaceBox) to fractions of the displayed rendition of `doc`. Returns null when
 * the box lies entirely outside the crop.
 *
 * `boxOrientation` is the orientation the box was normalised against (the item's
 * current effective orientation).
 */
export function faceBoxToDisplay(box, doc, boxOrientation = doc.orientation) {
  const p = pipeline(doc);
  const [W, H] = p.basis;
  const ob = normOrientation(boxOrientation);
  const [ow, oh] = orientedSize(ob, W, H);
  const toRaw = invert(orientationMatrix(ob, W, H));
  const r = mapRect(toRaw, { x: box.x * ow, y: box.y * oh, w: box.w * ow, h: box.h * oh });
  const d = mapRect(p.rawToDisplay, r);
  const [dw, dh] = p.display;
  const x0 = Math.max(0, d.x);
  const y0 = Math.max(0, d.y);
  const x1 = Math.min(dw, d.x + d.w);
  const y1 = Math.min(dh, d.y + d.h);
  if (x1 <= x0 || y1 <= y0) return null;
  return { x: x0 / dw, y: y0 / dh, w: (x1 - x0) / dw, h: (y1 - y0) / dh };
}

/** Inverse of faceBoxToDisplay(): a box drawn on the display → API FaceBox (clamped to 0…1). */
export function displayBoxToFace(box, doc, boxOrientation = doc.orientation) {
  const p = pipeline(doc);
  const [W, H] = p.basis;
  const [dw, dh] = p.display;
  const r = mapRect(p.displayToRaw, { x: box.x * dw, y: box.y * dh, w: box.w * dw, h: box.h * dh });
  const ob = normOrientation(boxOrientation);
  const [ow, oh] = orientedSize(ob, W, H);
  const o = mapRect(orientationMatrix(ob, W, H), r);
  const x0 = Math.max(0, o.x / ow);
  const y0 = Math.max(0, o.y / oh);
  const x1 = Math.min(1, (o.x + o.w) / ow);
  const y1 = Math.min(1, (o.y + o.h) / oh);
  return { x: x0, y: y0, w: Math.max(0, x1 - x0), h: Math.max(0, y1 - y0) };
}
