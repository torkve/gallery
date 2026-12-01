// The colour-adjustment clipboard: "Copy colour adjustments" in the editor writes it,
// "Paste" in the editor and the bulk bar's "Paste adjustments" read it. Kept per tab
// (sessionStorage), like Shotwell's per-session copy.

import { IDENTITY_ADJUSTMENTS, RANGES, isIdentityAdjustments } from './colour.js';

const CLIPBOARD_KEY = 'gallery.editor.adjustments';

/** Stores adjustments (the editor's / API's `Adjustments` shape); false when storage fails. */
export function writeCopiedAdjustments(adjustments) {
  try {
    sessionStorage.setItem(CLIPBOARD_KEY, JSON.stringify(adjustments));
    return true;
  } catch {
    return false;
  }
}

/**
 * The copied adjustments, completed with the identity values and checked against
 * the slider ranges, or null when nothing (valid) was copied.
 */
export function readCopiedAdjustments() {
  let raw = null;
  try {
    raw = JSON.parse(sessionStorage.getItem(CLIPBOARD_KEY) ?? 'null');
  } catch {
    raw = null;
  }
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const out = { ...IDENTITY_ADJUSTMENTS, expansion: { ...IDENTITY_ADJUSTMENTS.expansion } };
  for (const [k, [lo, hi]] of Object.entries(RANGES)) {
    if (raw[k] === undefined) continue;
    const v = Number(raw[k]);
    if (!Number.isFinite(v) || v < lo || v > hi) return null;
    out[k] = v;
  }
  if (raw.expansion !== undefined) {
    const { black, white } = raw.expansion ?? {};
    if (!Number.isInteger(black) || !Number.isInteger(white) || black < 0 || white > 255 || black >= white) return null;
    out.expansion = { black, white };
  }
  return out;
}

/** The `adjustments` argument of the bulk `set_adjustments` op (`null` clears). */
export function adjustmentsArg(adj) {
  return !adj || isIdentityAdjustments(adj) ? null : adj;
}
