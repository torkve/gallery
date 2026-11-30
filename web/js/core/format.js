// Locale-aware formatting (follows the active i18n language).

import { getLang, t } from './i18n.js';

function toDate(value) {
  if (value === null || value === undefined || value === '') return null;
  const d = value instanceof Date ? value : new Date(value);
  return Number.isNaN(d.getTime()) ? null : d;
}

/** "17 May 2024, 09:30" — `null` → "—". */
export function formatDateTime(value, opts = {}) {
  const d = toDate(value);
  if (!d) return '—';
  return new Intl.DateTimeFormat(getLang(), { dateStyle: 'medium', timeStyle: 'short', ...opts }).format(d);
}

/** "17 May 2024". */
export function formatDate(value, opts = {}) {
  const d = toDate(value);
  if (!d) return '—';
  return new Intl.DateTimeFormat(getLang(), { dateStyle: 'medium', ...opts }).format(d);
}

/** "5 minutes ago" / "in 3 days". */
export function formatRelative(value, now = Date.now()) {
  const d = toDate(value);
  if (!d) return '—';
  const seconds = Math.round((d.getTime() - now) / 1000);
  const abs = Math.abs(seconds);
  const rtf = new Intl.RelativeTimeFormat(getLang(), { numeric: 'auto' });
  if (abs < 45) return rtf.format(0, 'second');
  if (abs < 2700) return rtf.format(Math.round(seconds / 60), 'minute');
  if (abs < 79200) return rtf.format(Math.round(seconds / 3600), 'hour');
  if (abs < 2592000) return rtf.format(Math.round(seconds / 86400), 'day');
  if (abs < 31536000) return rtf.format(Math.round(seconds / 2592000), 'month');
  return rtf.format(Math.round(seconds / 31536000), 'year');
}

/** 1234567 → "1.2 MB" (decimal units). */
export function formatBytes(bytes) {
  if (bytes === null || bytes === undefined || Number.isNaN(Number(bytes))) return '—';
  const units = ['B', 'kB', 'MB', 'GB', 'TB', 'PB'];
  let v = Number(bytes);
  let i = 0;
  while (Math.abs(v) >= 1000 && i < units.length - 1) {
    v /= 1000;
    i += 1;
  }
  const n = new Intl.NumberFormat(getLang(), { maximumFractionDigits: v < 10 && i > 0 ? 1 : 0 }).format(v);
  return `${n} ${units[i]}`;
}

/** 93784 → "1 d 2 h 3 min". */
export function formatDuration(seconds) {
  if (seconds === null || seconds === undefined) return '—';
  let s = Math.max(0, Math.floor(Number(seconds)));
  const d = Math.floor(s / 86400);
  s -= d * 86400;
  const hrs = Math.floor(s / 3600);
  s -= hrs * 3600;
  const m = Math.floor(s / 60);
  const parts = [];
  if (d) parts.push(t('time.days', { count: d }));
  if (hrs) parts.push(t('time.hours', { count: hrs }));
  if (m || !parts.length) parts.push(t('time.minutes', { count: m }));
  return parts.join(' ');
}

/** "m:ss" for countdowns. */
export function formatClock(seconds) {
  const s = Math.max(0, Math.floor(seconds));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
}

/** Locale number formatting. */
export function formatNumber(n) {
  if (n === null || n === undefined) return '—';
  return new Intl.NumberFormat(getLang()).format(n);
}
