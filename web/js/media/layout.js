// Justified-row layout (pure functions, no DOM).
//
//   const rows = justifiedRows(aspects, { width: 1000, target: 220, gap: 4 });
//   // → [{ start, end, height, x: Float32Array, w: Float32Array }]  (end exclusive)
//
// Every row fills `width` exactly except the last one, which keeps the target height
// (left-aligned). Aspect ratios are clamped so panoramas and slivers stay usable.

export const MIN_ASPECT = 0.4;
export const MAX_ASPECT = 3.2;
/** Aspect of a 3:2 photo; used when the listing has no dimensions. */
export const DEFAULT_ASPECT = 1.5;

/** Width/height of a MediaSummary (clamped), DEFAULT_ASPECT when unknown. */
export function aspectOf(item) {
  const w = Number(item?.width);
  const hgt = Number(item?.height);
  if (!(w > 0) || !(hgt > 0)) return DEFAULT_ASPECT;
  return Math.min(MAX_ASPECT, Math.max(MIN_ASPECT, w / hgt));
}

/**
 * @param {ArrayLike<number>|((i:number)=>number)} aspects aspect of item i
 * @param {{ width: number, target: number, gap?: number, count?: number, maxHeight?: number }} o
 */
export function justifiedRows(aspects, o) {
  const aspectAt = typeof aspects === 'function' ? aspects : (i) => aspects[i];
  const n = o.count ?? aspects.length;
  const width = Math.max(1, o.width);
  const gap = o.gap ?? 4;
  const target = Math.max(24, o.target);
  const maxHeight = o.maxHeight ?? target * 1.6;
  const rows = [];
  let start = 0;
  let sum = 0;
  for (let i = 0; i < n; i++) {
    const a = aspectAt(i);
    sum += a;
    const count = i - start + 1;
    const natural = sum * target + gap * (count - 1);
    if (natural >= width) {
      const height = Math.min(maxHeight, (width - gap * (count - 1)) / sum);
      rows.push(makeRow(aspectAt, start, i + 1, height, gap, width, true));
      start = i + 1;
      sum = 0;
    }
  }
  if (start < n) rows.push(makeRow(aspectAt, start, n, target, gap, width, false));
  return rows;
}

function makeRow(aspectAt, start, end, height, gap, width, full) {
  const k = end - start;
  const x = new Float32Array(k);
  const w = new Float32Array(k);
  let cx = 0;
  for (let j = 0; j < k; j++) {
    x[j] = cx;
    w[j] = aspectAt(start + j) * height;
    cx += w[j] + gap;
  }
  if (full && k > 0) {
    // Distribute rounding so the row ends exactly at `width`.
    const used = cx - gap;
    const scale = (width - gap * (k - 1)) / Math.max(1, used - gap * (k - 1));
    let pos = 0;
    for (let j = 0; j < k; j++) {
      x[j] = pos;
      w[j] = j === k - 1 ? Math.max(1, width - pos) : w[j] * scale;
      pos += w[j] + gap;
    }
  } else if (k === 1 && w[0] > width) {
    w[0] = width;
  }
  return { start, end, height, x, w };
}

/**
 * Estimated height of `count` items laid out at `width` (rows + gaps), without
 * knowing their aspects.
 */
export function estimateHeight(count, { width, target, gap = 4, aspect = DEFAULT_ASPECT }) {
  if (count <= 0) return 0;
  const perRow = Math.max(1, (width + gap) / (aspect * target + gap));
  const rows = Math.ceil(count / perRow);
  const fullHeight = Math.min(target * 1.6, (width - gap * (perRow - 1)) / (perRow * aspect));
  return rows * (fullHeight + gap);
}
