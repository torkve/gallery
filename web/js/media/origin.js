// Import origins (MediaOrigin, docs/API.md): their names, and the `origin` /
// `origin_device` filter pair as one select value (`shotwell`, `device:3`).

import { t } from '../core/i18n.js';
import './strings.js';

/** Every origin, in the server's order. */
export const ORIGINS = ['shotwell', 'device', 'web', 'cli', 'reconcile', 'other'];

/**
 * "Shotwell", "phone “Pixel 8”", "phone “Pixel 8” (unpaired)", "a removed phone", …
 * @param {string} origin
 * @param {{ name: string, revoked: boolean } | null} [device] the uploading phone
 */
export function originLabel(origin, device) {
  if (origin === 'device') {
    if (!device) return t('media.origin.deviceRemoved');
    return t(device.revoked ? 'media.origin.deviceRevoked' : 'media.origin.deviceNamed', { name: device.name });
  }
  return ORIGINS.includes(origin) ? t(`media.origin.${origin}`) : origin;
}

/** The select value of an origin filter: `origin`, or `device:<id>` for one phone. */
export function originValue(origin, device) {
  return device != null ? `device:${device}` : origin ?? '';
}

/** A select value → `{ origin, origin_device }` (`{}` for '' or garbage). */
export function parseOriginValue(v) {
  const m = /^device:([1-9]\d*)$/.exec(v ?? '');
  if (m && Number.isSafeInteger(Number(m[1]))) return { origin: 'device', origin_device: Number(m[1]) };
  return ORIGINS.includes(v) ? { origin: v } : {};
}
