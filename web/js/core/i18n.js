// Internationalisation: `t(key, params)` with en and ru dictionaries.
//
// Keys are flat dotted strings ("settings.passkeys.add"). Values are strings with
// {name} placeholders, or plural objects selected by params.count through
// Intl.PluralRules: { one: '{count} photo', few: '{count} фото', many: …, other: … }.
// Missing keys fall back to English, then to the key itself (and warn once).
//
// Core strings live in js/i18n/en.js and ru.js. A feature view keeps its own
// strings next to it and registers them when its module loads:
//
//   import { addStrings, t } from '../../core/i18n.js';
//   addStrings({ en: { 'events.title': 'Events' }, ru: { 'events.title': 'События' } });
//
// The language is chosen from navigator.languages unless the user picked one in
// Settings (stored in localStorage under "gallery.lang"). Changing the language
// re-renders the shell and the current view (app.js listens to `lang:changed`).

import en from '../i18n/en.js';
import ru from '../i18n/ru.js';
import { bus } from './store.js';

export const LANGS = ['en', 'ru'];
const STORAGE_KEY = 'gallery.lang';

const dicts = { en: { ...en }, ru: { ...ru } };
const warned = new Set();
let lang = detect();
let plural = new Intl.PluralRules(lang);

function stored() {
  try {
    const v = localStorage.getItem(STORAGE_KEY);
    return LANGS.includes(v) ? v : null;
  } catch {
    return null;
  }
}

function detect() {
  const pref = stored();
  if (pref) return pref;
  const wanted = navigator.languages?.length ? navigator.languages : [navigator.language || 'en'];
  for (const l of wanted) {
    const base = String(l).toLowerCase().split('-')[0];
    if (LANGS.includes(base)) return base;
  }
  return 'en';
}

/** The active language code ("en" | "ru"). */
export function getLang() {
  return lang;
}

/** The stored preference: "auto" or a language code. */
export function langPreference() {
  return stored() ?? 'auto';
}

/** Sets the preference ("auto" or a code) and switches the active language. */
export function setLang(pref) {
  try {
    if (pref === 'auto') localStorage.removeItem(STORAGE_KEY);
    else if (LANGS.includes(pref)) localStorage.setItem(STORAGE_KEY, pref);
  } catch {
    // Private mode: the choice lasts for this page only.
  }
  const next = pref === 'auto' ? detect() : LANGS.includes(pref) ? pref : lang;
  if (next === lang) return;
  lang = next;
  plural = new Intl.PluralRules(lang);
  document.documentElement.lang = lang;
  bus.emit('lang:changed', { lang });
}

/** Merges strings: addStrings({ en: {...}, ru: {...} }). Later additions win. */
export function addStrings(byLang) {
  for (const [code, strings] of Object.entries(byLang)) {
    if (!dicts[code]) dicts[code] = {};
    Object.assign(dicts[code], strings);
  }
}

/** True when the key exists in the active language or in English. */
export function hasKey(key) {
  return key in dicts[lang] || key in dicts.en;
}

/** The keys of a language's dictionary (tests compare en and ru). */
export function keysOf(code) {
  return Object.keys(dicts[code] ?? {});
}

/**
 * Translates `key`, interpolating {placeholders} from params. A plural entry is
 * selected by params.count.
 */
export function t(key, params) {
  let value = dicts[lang][key];
  if (value === undefined) value = dicts.en[key];
  if (value === undefined) {
    if (!warned.has(key)) {
      warned.add(key);
      console.warn(`i18n: missing key ${key}`);
    }
    return key;
  }
  if (typeof value === 'object') {
    const count = Number(params?.count ?? 0);
    const rules = value === dicts.en[key] && lang !== 'en' ? new Intl.PluralRules('en') : plural;
    value = value[rules.select(count)] ?? value.other ?? '';
  }
  if (!params) return value;
  return value.replace(/\{(\w+)\}/g, (m, name) => (name in params ? String(params[name]) : m));
}

document.documentElement.lang = lang;
