// Client-side colour preview: a port of the server's Shotwell colour pipeline
// (gallery-media render/adjust.rs ← Shotwell ColorTransformation.vala) on ImageData.
// It runs on the downscaled on-screen image, so it is a preview; the server's render
// is authoritative. Also: the red-eye operation and the RGB histogram.

const f = Math.fround;

/** Identity adjustments (every slider 0, levels 0…255). */
export const IDENTITY_ADJUSTMENTS = Object.freeze({
  exposure: 0, contrast: 0, saturation: 0, tint: 0, temperature: 0, shadows: 0, highlights: 0,
  expansion: Object.freeze({ black: 0, white: 255 }),
});

/** Slider ranges (Shotwell's; gallery-types Edits::validate). */
export const RANGES = {
  exposure: [-16, 16], contrast: [-16, 16], saturation: [-16, 16], tint: [-16, 16],
  temperature: [-16, 16], shadows: [0, 32], highlights: [-32, 0],
};

export function isIdentityAdjustments(a) {
  if (!a) return true;
  for (const k of Object.keys(RANGES)) if ((a[k] ?? 0) !== 0) return false;
  const e = a.expansion ?? IDENTITY_ADJUSTMENTS.expansion;
  return e.black === 0 && e.white === 255;
}

function expansionTable(black, white) {
  let w = Math.min(255, Math.max(0, white | 0));
  let b = Math.min(255, Math.max(0, black | 0));
  if (b === w) {
    if (b === 0) w = 1;
    else if (w === 255) b = 254;
    else b = w - 1;
  }
  if (b === 0 && w === 255) return null;
  const t = new Float32Array(256);
  const lo = f(b / 255);
  const hi = f(w / 255);
  const slope = f(1 / f(hi - lo));
  const icpt = f(-f(lo / f(hi - lo)));
  let i = 0;
  for (; i <= b && i < 256; i++) t[i] = 0;
  for (; i < w && i < 256; i++) t[i] = f(f(slope * f(i / 255)) + icpt);
  for (; i < 256; i++) t[i] = 1;
  return t;
}

function hermite(x) {
  if (x < 0 || x > 1) return 0;
  const dep = f(6 * f(f(f(x * x) * x) - f(2 * f(x * x)) + x));
  return Math.min(1, Math.max(0, dep));
}

function shadowsTable(intensity) {
  if (!intensity) return null;
  const shift = f(0.5 * Math.min(1, Math.max(0, f(intensity / 32))));
  const t = new Float32Array(256);
  for (let i = 0; i < 256; i++) {
    const x = f(i / 255);
    const w = hermite(x);
    t[i] = f(f(w * f(x + shift)) + f(f(1 - w) * x));
  }
  return t;
}

function highlightsTable(intensity) {
  if (!intensity) return null;
  const shift = f(0.5 * Math.min(1, Math.max(0, f(intensity / -32))));
  const t = new Float32Array(256);
  for (let i = 0; i < 256; i++) {
    const x = f(i / 255);
    const w = hermite(f(1 - x));
    t[i] = f(f(w * f(x - shift)) + f(f(1 - w) * x));
  }
  return t;
}

const ID = [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1];
const clampP = (p) => Math.min(16, Math.max(-16, p));

function temperatureMatrix(p0) {
  const p = clampP(p0);
  if (!p) return null;
  const a = f(f(p / 16) * 0.33);
  const m = ID.slice();
  m[11] = f(m[11] - a);
  m[7] = f(m[7] + a / 2);
  m[3] = f(m[3] + a / 2);
  return m;
}

function tintMatrix(p0) {
  const p = clampP(p0);
  if (!p) return null;
  const a = f(f(p / 16) * 0.25);
  const m = ID.slice();
  m[11] = f(m[11] - a / 2);
  m[7] = f(m[7] + a);
  m[3] = f(m[3] - a / 2);
  return m;
}

function saturationMatrix(p0) {
  const p = clampP(p0);
  if (!p) return null;
  const a = f(f(p / 16) + 1);
  const off = f(f(1 - a) * f(0.3333333));
  const m = ID.slice();
  m[0] = f(off + a); m[1] = off; m[2] = off;
  m[4] = off; m[5] = f(off + a); m[6] = off;
  m[8] = off; m[9] = off; m[10] = f(off + a);
  return m;
}

function exposureMatrix(p0) {
  const p = clampP(p0);
  if (!p) return null;
  const a = f(f(f(p + 16) / 32) + 0.5);
  const m = ID.slice();
  m[0] = a; m[5] = a; m[10] = a;
  return m;
}

function contrastMatrix(p0) {
  const p = clampP(p0);
  if (!p) return null;
  const adj = f(f(p / 16) * 0.5);
  const coeff = f(1 + adj);
  const off = f(adj / -2);
  const m = ID.slice();
  m[0] = coeff; m[5] = coeff; m[10] = coeff;
  m[3] = off; m[7] = off; m[11] = off;
  return m;
}

const tableIndex = (v) => Math.min(255, Math.max(0, Math.trunc(v * 255)));

function composeTables(pre, next) {
  for (let i = 0; i < 256; i++) pre[i] = Math.min(1, Math.max(0, next[tableIndex(pre[i])]));
}

function composeMatrices(pre, next) {
  const r = new Array(16);
  for (let row = 0; row < 4; row++) {
    for (let col = 0; col < 4; col++) {
      r[row * 4 + col] = f(next[row * 4] * pre[col] + next[row * 4 + 1] * pre[4 + col] + next[row * 4 + 2] * pre[8 + col] + next[row * 4 + 3] * pre[12 + col]);
    }
  }
  return r;
}

/**
 * Compiles adjustments into { table: Float32Array|null, matrix: number[16]|null }
 * (Shotwell's order: expansion → shadows → highlights as one light-value table, then
 * temperature → tint → saturation → exposure → contrast as one matrix).
 */
export function compileAdjustments(adj) {
  const a = { ...IDENTITY_ADJUSTMENTS, ...(adj ?? {}) };
  const e = a.expansion ?? IDENTITY_ADJUSTMENTS.expansion;
  let table = null;
  for (const t of [expansionTable(e.black, e.white), shadowsTable(a.shadows), highlightsTable(a.highlights)]) {
    if (!t) continue;
    if (table) composeTables(table, t);
    else table = t;
  }
  let matrix = null;
  for (const m of [temperatureMatrix(a.temperature), tintMatrix(a.tint), saturationMatrix(a.saturation), exposureMatrix(a.exposure), contrastMatrix(a.contrast)]) {
    if (!m) continue;
    matrix = matrix ? composeMatrices(matrix, m) : m;
  }
  return { table, matrix };
}

/** Applies compiled adjustments to RGBA ImageData in place. */
export function applyAdjustments(imageData, compiled) {
  const { table, matrix } = compiled;
  if (!table && !matrix) return;
  const d = imageData.data;
  const m = matrix;
  for (let i = 0; i < d.length; i += 4) {
    let r = d[i] / 255;
    let g = d[i + 1] / 255;
    let b = d[i + 2] / 255;
    if (table) {
      const max = r > g ? (r > b ? r : b) : g > b ? g : b;
      const min = r < g ? (r < b ? r : b) : g < b ? g : b;
      const delta = max - min;
      const v = Math.min(1, Math.max(0, table[tableIndex(max)]));
      if (max === 0 || delta === 0) {
        r = g = b = v;
      } else {
        const s = delta / max;
        let hue;
        if (r === max) hue = (g - b) / delta;
        else if (g === max) hue = 2 + (b - r) / delta;
        else hue = 4 + (r - g) / delta;
        hue *= 60;
        if (hue < 0) hue += 360;
        if (hue >= 360) hue = 0;
        const hh = hue / 60;
        const hi = Math.trunc(hh);
        const fr = hh - hi;
        const p = v * (1 - s);
        const q = v * (1 - s * fr);
        const t = v * (1 - s * (1 - fr));
        switch (hi) {
          case 1: r = q; g = v; b = p; break;
          case 2: r = p; g = v; b = t; break;
          case 3: r = p; g = q; b = v; break;
          case 4: r = t; g = p; b = v; break;
          case 5: r = v; g = p; b = q; break;
          default: r = v; g = t; b = p;
        }
      }
    }
    if (m) {
      const nr = r * m[0] + g * m[1] + b * m[2] + m[3];
      const ng = r * m[4] + g * m[5] + b * m[6] + m[7];
      const nb = r * m[8] + g * m[9] + b * m[10] + m[11];
      r = nr < 0 ? 0 : nr > 1 ? 1 : nr;
      g = ng < 0 ? 0 : ng > 1 ? 1 : ng;
      b = nb < 0 ? 0 : nb > 1 ? 1 : nb;
    }
    d[i] = (r * 255) | 0;
    d[i + 1] = (g * 255) | 0;
    d[i + 2] = (b * 255) | 0;
  }
}

/**
 * Red-eye (Shotwell red_reduce_pixel): inside each circle the red channel becomes
 * (green + blue) / 2. Circles are in the pixel coordinates of `imageData`.
 */
export function applyRedEye(imageData, circles) {
  const { width: w, height: h, data: d } = imageData;
  for (const c of circles) {
    const r = Math.max(1, Math.round(c.radius));
    const cx = Math.round(c.x);
    const cy = Math.round(c.y);
    for (let y = Math.max(0, cy - r); y <= Math.min(h - 1, cy + r); y++) {
      const dy = y - cy;
      const half = Math.floor(Math.sqrt(Math.max(0, r * r - dy * dy)) + 0.5);
      for (let x = Math.max(0, cx - half); x <= Math.min(w - 1, cx + half); x++) {
        const i = (y * w + x) * 4;
        d[i] = (d[i + 1] + d[i + 2]) >> 1;
      }
    }
  }
}

/** RGB + light-value histograms (256 bins each) of RGBA ImageData. */
export function histogram(imageData) {
  const r = new Uint32Array(256);
  const g = new Uint32Array(256);
  const b = new Uint32Array(256);
  const v = new Uint32Array(256);
  const d = imageData.data;
  for (let i = 0; i < d.length; i += 4) {
    if (d[i + 3] === 0) continue;
    r[d[i]]++;
    g[d[i + 1]]++;
    b[d[i + 2]]++;
    v[Math.max(d[i], d[i + 1], d[i + 2])]++;
  }
  return { r, g, b, v };
}
