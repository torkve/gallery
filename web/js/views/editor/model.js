// The editor's document model: conversion between the API's `Edits` and the
// editor's working document, the server's validation rules, and the undo history.
//
// Working document (plain, immutable objects; every change makes a new one):
//   { basis: {width, height}, orientation: 1…8 (effective), straighten: deg,
//     crop: {left, top, right, bottom} | null (straightened canvas, inclusive),
//     redeye: [{x, y, radius}] (raw master pixels), adjustments: {…} (identity = all 0) }

import { IDENTITY_ADJUSTMENTS, RANGES, isIdentityAdjustments } from './colour.js';
import { normOrientation, straightenedSize } from './geometry.js';

export const EDITS_VERSION = 1;

/** Plain deep copy of a JSON-like value. */
function copy(v) {
  return v === undefined ? undefined : JSON.parse(JSON.stringify(v));
}

/**
 * The working document for an item.
 * @param {object|null} edits         MediaDetail.edits
 * @param {number} fileOrientation    MediaDetail.orientation (EXIF of the master)
 * @param {{width:number,height:number}} basis  dimensions to use when edits carry none
 */
export function fromEdits(edits, fileOrientation, basis) {
  const e = edits ?? {};
  return freeze({
    basis: e.basis ? { width: e.basis.width, height: e.basis.height } : { width: basis.width, height: basis.height },
    orientation: normOrientation(e.orientation ?? fileOrientation),
    straighten: Number.isFinite(e.straighten_deg) ? e.straighten_deg : 0,
    crop: e.crop ? { ...e.crop } : null,
    redeye: (e.redeye ?? []).map((r) => ({ x: r.x, y: r.y, radius: r.radius })),
    adjustments: { ...IDENTITY_ADJUSTMENTS, ...(e.adjustments ?? {}), expansion: { ...IDENTITY_ADJUSTMENTS.expansion, ...(e.adjustments?.expansion ?? {}) } },
  });
}

/** The API `Edits` document for a working document (no-op operations are omitted). */
export function toEdits(doc, fileOrientation) {
  const out = { version: EDITS_VERSION };
  const geometry = doc.crop || doc.redeye.length;
  if (geometry || doc.straighten) out.basis = { width: doc.basis.width, height: doc.basis.height };
  if (doc.redeye.length) out.redeye = doc.redeye.map((r) => ({ x: Math.round(r.x), y: Math.round(r.y), radius: Math.max(1, Math.round(r.radius)) }));
  if (doc.straighten) out.straighten_deg = round(doc.straighten, 3);
  if (doc.crop) out.crop = { ...doc.crop };
  if (normOrientation(doc.orientation) !== normOrientation(fileOrientation)) out.orientation = normOrientation(doc.orientation);
  if (!isIdentityAdjustments(doc.adjustments)) {
    const a = {};
    for (const k of Object.keys(RANGES)) a[k] = round(doc.adjustments[k] ?? 0, 3);
    a.expansion = { black: doc.adjustments.expansion.black | 0, white: doc.adjustments.expansion.white | 0 };
    out.adjustments = a;
  }
  return out;
}

function round(v, digits) {
  const p = 10 ** digits;
  return Math.round(v * p) / p;
}

/** Whether an `Edits` document has no operations. */
export function isIdentityEdits(e) {
  return !e || (!e.redeye?.length && !e.straighten_deg && !e.crop && !e.orientation && isIdentityAdjustments(e.adjustments));
}

/**
 * The server's rules (gallery-types Edits::validate). Returns null when valid, else
 * a short reason. The editor never sends a document that fails here.
 */
export function validateEdits(e) {
  if (!e || e.version !== EDITS_VERSION) return 'version';
  const needsBasis = (e.redeye?.length ?? 0) > 0 || !!e.crop;
  if (needsBasis && !e.basis) return 'basis';
  const intOk = (v, lo = 0) => Number.isInteger(v) && v >= lo;
  if (e.basis && !(intOk(e.basis.width, 1) && intOk(e.basis.height, 1))) return 'basis';
  if (e.straighten_deg !== undefined && e.straighten_deg !== null) {
    const a = e.straighten_deg;
    if (!Number.isFinite(a) || a < -45 || a > 45) return 'straighten';
  }
  if (e.crop && e.basis) {
    const c = e.crop;
    if (![c.left, c.top, c.right, c.bottom].every((v) => intOk(v))) return 'crop';
    const [w, h] = straightenedSize(e.basis.width, e.basis.height, e.straighten_deg ?? 0);
    if (c.left > c.right || c.top > c.bottom || c.right >= w || c.bottom >= h) return 'crop';
  }
  for (const r of e.redeye ?? []) {
    if (!Number.isInteger(r.x) || !Number.isInteger(r.y) || !intOk(r.radius, 1)) return 'redeye';
    if (r.x < 0 || r.y < 0 || r.x >= e.basis.width || r.y >= e.basis.height) return 'redeye';
  }
  if (e.orientation !== undefined && e.orientation !== null && !(Number.isInteger(e.orientation) && e.orientation >= 1 && e.orientation <= 8)) return 'orientation';
  if (e.adjustments) {
    for (const [k, [lo, hi]] of Object.entries(RANGES)) {
      const v = e.adjustments[k] ?? 0;
      if (!Number.isFinite(v) || v < lo || v > hi) return `adjustments.${k}`;
    }
    const x = e.adjustments.expansion ?? { black: 0, white: 255 };
    if (!intOk(x.black) || !intOk(x.white) || x.black > 255 || x.white > 255 || x.black >= x.white) return 'adjustments.expansion';
  }
  return null;
}

/** Returns a frozen copy of a document with `patch` applied (shallow keys). */
export function update(doc, patch) {
  return freeze({ ...copy(doc), ...copy(patch) });
}

function freeze(doc) {
  Object.freeze(doc.basis);
  if (doc.crop) Object.freeze(doc.crop);
  doc.redeye.forEach(Object.freeze);
  Object.freeze(doc.redeye);
  Object.freeze(doc.adjustments.expansion);
  Object.freeze(doc.adjustments);
  return Object.freeze(doc);
}

/** Structural equality of two documents. */
export function sameDoc(a, b) {
  return JSON.stringify(a) === JSON.stringify(b);
}

/**
 * Undo history of documents.
 *   const h = createHistory(doc); h.push(next, 'crop'); h.undo(); h.redo(); h.current
 */
export function createHistory(initial) {
  const entries = [{ doc: initial, label: null }];
  let index = 0;
  const subs = new Set();
  const emit = () => subs.forEach((fn) => fn());
  return {
    get current() {
      return entries[index].doc;
    },
    get initial() {
      return entries[0].doc;
    },
    get canUndo() {
      return index > 0;
    },
    get canRedo() {
      return index < entries.length - 1;
    },
    /** Label of the step undo would revert / redo would re-apply. */
    get undoLabel() {
      return index > 0 ? entries[index].label : null;
    },
    get redoLabel() {
      return index < entries.length - 1 ? entries[index + 1].label : null;
    },
    push(doc, label) {
      if (sameDoc(doc, entries[index].doc)) return false;
      entries.splice(index + 1);
      entries.push({ doc, label });
      index = entries.length - 1;
      if (entries.length > 200) {
        entries.splice(1, 1);
        index -= 1;
      }
      emit();
      return true;
    },
    undo() {
      if (index === 0) return false;
      index -= 1;
      emit();
      return true;
    },
    redo() {
      if (index >= entries.length - 1) return false;
      index += 1;
      emit();
      return true;
    },
    /** Replaces the whole history with one document (after a reload). */
    reset(doc) {
      entries.splice(0, entries.length, { doc, label: null });
      index = 0;
      emit();
    },
    subscribe(fn) {
      subs.add(fn);
      return () => subs.delete(fn);
    },
  };
}
