// The editing source: the unedited image in raw (unrotated master) orientation,
// downscaled to at most MAX_EDGE, as a canvas the stage draws from.
//
// `GET /media/{id}/preview?edits=none` is the current file rendered without the
// saved edits (with its EXIF orientation applied), whatever its format — so crop,
// straighten and red-eye work on already edited RAW/HEIC items too.

import { apiUrl } from '../../core/api.js';
import { invert, orientationMatrix, orientedSize, swapsDimensions } from './geometry.js';

export const MAX_EDGE = 2048;

/** The file whose pixels are rendered (MediaDetail.files[].current), else the master. */
export function currentFile(detail) {
  const files = detail.files ?? [];
  return files.find((f) => f.current) ?? files.find((f) => f.role === 'master') ?? null;
}

/**
 * Basis (unrotated master dimensions) for a new edit document: the current file's
 * dimensions, else the item's displayed dimensions with the file orientation undone.
 */
export function guessBasis(detail) {
  if (detail.edits?.basis) return { width: detail.edits.basis.width, height: detail.edits.basis.height };
  const f = currentFile(detail);
  if (f?.width && f?.height) return { width: f.width, height: f.height };
  if (detail.width && detail.height) {
    const [w, h] = swapsDimensions(detail.orientation) ? [detail.height, detail.width] : [detail.width, detail.height];
    return { width: w, height: h };
  }
  return null;
}

/** Query of the unedited preview: without the saved edits, cache-busted by the revision. */
export function sourceQuery(detail) {
  return { edits: 'none', v: detail.edits_rev };
}

/** The unedited preview URL of an item. */
export function sourceUrl(detail) {
  return apiUrl(`/media/${detail.id}/preview`, sourceQuery(detail));
}

function loadImage(url, signal) {
  return new Promise((resolve, reject) => {
    const img = new Image();
    img.decoding = 'async';
    const done = () => {
      signal?.removeEventListener('abort', onAbort);
    };
    const onAbort = () => {
      img.src = '';
      done();
      reject(new DOMException('aborted', 'AbortError'));
    };
    signal?.addEventListener('abort', onAbort, { once: true });
    img.addEventListener('load', () => {
      done();
      resolve(img);
    }, { once: true });
    img.addEventListener('error', () => {
      done();
      reject(new Error(`image failed: ${url}`));
    }, { once: true });
    img.src = url;
  });
}

/**
 * Loads the source → { canvas, k, kind, reliable, basis, sourceOrientation }.
 * `canvas` holds the raw-orientation pixels at `k` × the basis (k ≤ 1).
 *
 * @param {object} detail MediaDetail
 * @param {{width, height}} basis
 * @param {AbortSignal} [signal]
 */
export async function loadSource(detail, basis, signal) {
  const img = await loadImage(sourceUrl(detail), signal);
  const W = basis.width;
  const H = basis.height;
  // Orientation the decoded pixels carry: the file's EXIF orientation (the server
  // applies it to the unedited preview).
  let o = detail.orientation ?? 1;
  let nw = img.naturalWidth;
  let nh = img.naturalHeight;
  const [ow, oh] = orientedSize(o, W, H);
  if (!nw || !nh) {
    // An image without intrinsic size (SVG in mock mode): treat it as the oriented basis.
    const k0 = Math.min(1, MAX_EDGE / Math.max(ow, oh));
    nw = Math.max(1, Math.round(ow * k0));
    nh = Math.max(1, Math.round(oh * k0));
  } else if (swapsDimensions(o)) {
    // If the decoder did not apply a 90° orientation, the aspect is the raw one.
    const asOriented = Math.abs(nw / nh - ow / oh);
    const asRaw = Math.abs(nw / nh - W / H);
    if (asRaw + 1e-6 < asOriented) o = 1;
  }
  // Raw-orientation size of the decoded pixels, capped.
  const [rw0, rh0] = swapsDimensions(o) ? [nh, nw] : [nw, nh];
  const cap = Math.min(1, MAX_EDGE / Math.max(rw0, rh0));
  const rw = Math.max(1, Math.round(rw0 * cap));
  const rh = Math.max(1, Math.round(rh0 * cap));
  const canvas = document.createElement('canvas');
  canvas.width = rw;
  canvas.height = rh;
  const ctx = canvas.getContext('2d', { willReadFrequently: true });
  // oriented (what the decoder gave) → raw.
  const m = invert(orientationMatrix(o, rw, rh));
  ctx.setTransform(m[0], m[1], m[2], m[3], m[4], m[5]);
  const [dw, dh] = orientedSize(o, rw, rh);
  ctx.drawImage(img, 0, 0, dw, dh);
  ctx.setTransform(1, 0, 0, 1, 0, 0);
  return {
    canvas,
    // Source pixels per basis pixel (the two axes agree up to rounding).
    k: rw / W,
    ky: rh / H,
    kind: 'preview',
    reliable: true,
    sourceOrientation: o,
  };
}
