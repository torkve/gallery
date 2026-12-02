// Search model: the ad-hoc filters (URL ⇄ /media query ⇄ SearchQuery AST) and the
// builder's group/rule tree (⇄ SearchQuery AST, docs/API.md SearchQuery).
//
// Ad-hoc URL keys (on /searches): q, kind, rating (minimum), rmax (maximum; equal
// to `rating` = exactly), flagged (1|0), from, to (local dates, inclusive), tag,
// event, person, loc (1 = has a location, 0 = has none), edits (1 = has edits),
// noevent (1), origin + origin_device (as on GET /media), hidden (true|only;
// administrators only). Criteria GET /media has no
// plain parameter for travel as a SearchQuery in its `query` parameter. `hidden` is
// never part of a SearchQuery: saved searches are shared, hidden items are not.

import { hasRole } from '../../core/session.js';
import { ORIGINS, originValue, parseOriginValue } from '../../media/origin.js';

export const ADHOC_KEYS = ['q', 'kind', 'rating', 'rmax', 'flagged', 'from', 'to', 'tag', 'event', 'person', 'loc', 'edits', 'noevent', 'origin', 'origin_device', 'hidden'];

/** Values of the ad-hoc `hidden` filter (GET /media `hidden=`). */
export const HIDDEN_MODES = ['true', 'only'];

const RATING = /^-?[0-5]$/;

/** Ad-hoc filters from URLSearchParams (invalid values dropped). */
export function adhocFromQuery(params) {
  const f = {};
  const get = (k) => (params.get(k) ?? '').trim();
  if (get('q')) f.q = get('q');
  if (['photo', 'video', 'raw'].includes(get('kind'))) f.kind = get('kind');
  if (RATING.test(get('rating')) && Number(get('rating')) >= -1) f.rating = Number(get('rating'));
  if (RATING.test(get('rmax')) && Number(get('rmax')) >= -1) f.rmax = Number(get('rmax'));
  if (get('flagged') === '1' || get('flagged') === '0') f.flagged = get('flagged') === '1';
  if (/^\d{4}-\d{2}-\d{2}$/.test(get('from'))) f.from = get('from');
  if (/^\d{4}-\d{2}-\d{2}$/.test(get('to'))) f.to = get('to');
  for (const k of ['tag', 'event', 'person']) if (/^\d+$/.test(get(k)) && Number(get(k)) > 0) f[k] = Number(get(k));
  if (get('loc') === '1' || get('loc') === '0') f.loc = get('loc') === '1';
  if (get('edits') === '1') f.edits = true;
  // "No event" and "in event X" exclude each other; the explicit event wins.
  if (get('noevent') === '1' && !f.event) f.noevent = true;
  // One filter value: `shotwell`, …, or `device:<id>` (origin_device implies origin=device).
  let origin = parseOriginValue(`device:${get('origin_device')}`);
  if (!origin.origin) origin = parseOriginValue(get('origin'));
  if (origin.origin) f.origin = originValue(origin.origin, origin.origin_device);
  // Hidden items exist only for administrators (a stale URL is ignored for others).
  if (HIDDEN_MODES.includes(get('hidden')) && hasRole('admin')) f.hidden = get('hidden');
  return f;
}

/** URL query string ("?…" or "") of ad-hoc filters. */
export function adhocToSearch(f) {
  const p = new URLSearchParams();
  if (f.q) p.set('q', f.q);
  if (f.kind) p.set('kind', f.kind);
  if (f.rating !== undefined) p.set('rating', String(f.rating));
  if (f.rmax !== undefined) p.set('rmax', String(f.rmax));
  if (f.flagged !== undefined) p.set('flagged', f.flagged ? '1' : '0');
  if (f.from) p.set('from', f.from);
  if (f.to) p.set('to', f.to);
  for (const k of ['tag', 'event', 'person']) if (f[k]) p.set(k, String(f[k]));
  if (f.loc !== undefined) p.set('loc', f.loc ? '1' : '0');
  if (f.edits) p.set('edits', '1');
  if (f.noevent) p.set('noevent', '1');
  for (const [k, v] of Object.entries(parseOriginValue(f.origin))) p.set(k, String(v));
  if (f.hidden) p.set('hidden', f.hidden);
  const s = p.toString();
  return s ? `?${s}` : '';
}

export function hasAdhoc(f) {
  return Object.keys(f).length > 0;
}

function localDay(day, plusDays = 0) {
  const [y, m, d] = day.split('-').map(Number);
  return new Date(Date.UTC(y, m - 1, d + plusDays));
}

function dayKey(d) {
  return d.toISOString().slice(0, 10);
}

/** The SearchQuery criteria of ad-hoc filters /media has no parameter for. */
function extraCriteria(f) {
  const of = [];
  if (f.rmax !== undefined) {
    if (f.rating !== undefined && f.rating === f.rmax) of.push({ op: 'rating', cmp: 'eq', value: f.rmax });
    else of.push({ op: 'rating', cmp: 'lte', value: f.rmax });
  }
  if (f.loc !== undefined) of.push({ op: 'has_location', value: f.loc });
  if (f.edits) of.push({ op: 'modified', value: true });
  if (f.noevent) of.push({ op: 'no_event' });
  return of;
}

/** The `query` parameter of /media for a list of criteria (undefined when empty). */
export function mediaQueryParam(criteria) {
  if (!criteria.length) return undefined;
  return JSON.stringify(criteria.length === 1 ? criteria[0] : { op: 'all', of: criteria });
}

/** The GET /media filters of ad-hoc filters. */
export function adhocToMedia(f) {
  const q = {};
  if (f.q) q.q = f.q;
  if (f.kind) q.kind = f.kind;
  if (f.rating !== undefined && !(f.rmax !== undefined && f.rmax === f.rating)) q.rating_min = f.rating;
  if (f.flagged !== undefined) q.flagged = f.flagged;
  // Local calendar days, the same days the timeline groups by.
  if (f.from) q.local_from = f.from;
  if (f.to) q.local_to = dayKey(localDay(f.to, 1)); // exclusive: the day after
  if (f.tag) q.tag = f.tag;
  if (f.event) q.event = f.event;
  if (f.person) q.person = f.person;
  Object.assign(q, parseOriginValue(f.origin));
  if (f.hidden) q.hidden = f.hidden;
  const query = mediaQueryParam(extraCriteria(f));
  if (query) q.query = query;
  return q;
}

function shiftDay(day, n) {
  return dayKey(localDay(day, n));
}

/** The equivalent SearchQuery of ad-hoc filters (for "Save as search"); the
 * `hidden` filter has no SearchQuery form and is left out. */
export function adhocToAst(f) {
  const of = [];
  if (f.q) for (const term of f.q.split(/\s+/).filter(Boolean)) of.push({ op: 'text', field: 'any', mode: 'contains', value: term });
  if (f.kind) of.push({ op: 'kind', kind: f.kind });
  const exactly = f.rating !== undefined && f.rmax !== undefined && f.rating === f.rmax;
  if (f.rating !== undefined && !exactly) of.push({ op: 'rating', cmp: 'gte', value: f.rating });
  if (f.flagged !== undefined) of.push({ op: 'flagged', value: f.flagged });
  if (f.from && f.to) of.push({ op: 'taken', cmp: 'between', date: f.from, until: f.to });
  else if (f.from) of.push({ op: 'taken', cmp: 'after', date: shiftDay(f.from, -1) });
  else if (f.to) of.push({ op: 'taken', cmp: 'before', date: shiftDay(f.to, 1) });
  if (f.tag) of.push({ op: 'tag', tag: f.tag, descendants: true });
  if (f.event) of.push({ op: 'event', event: f.event });
  if (f.person) of.push({ op: 'person', person: f.person });
  const origin = parseOriginValue(f.origin);
  if (origin.origin) of.push({ op: 'origin', origin: origin.origin, ...(origin.origin_device ? { device: origin.origin_device } : {}) });
  of.push(...extraCriteria(f));
  return { op: 'all', of };
}

// ----------------------------------------------------------------------------- builder model

/** Every leaf criterion of the AST with its default fields (builder order). */
export const RULES = [
  { op: 'text', defaults: { field: 'any', mode: 'contains', value: '' } },
  { op: 'kind', defaults: { kind: 'photo' } },
  { op: 'format', defaults: { format: 'jpeg' } },
  { op: 'flagged', defaults: { value: true } },
  { op: 'rating', defaults: { cmp: 'gte', value: 3 } },
  { op: 'taken', defaults: { cmp: 'on', date: null, until: null } },
  { op: 'modified', defaults: { value: true } },
  { op: 'modified_by', defaults: { change: 'edits', value: true } },
  { op: 'tag', defaults: { tag: null, descendants: true } },
  { op: 'untagged', defaults: {} },
  { op: 'event', defaults: { event: null } },
  { op: 'no_event', defaults: {} },
  { op: 'person', defaults: { person: null } },
  { op: 'place', defaults: { place: null } },
  { op: 'has_location', defaults: { value: true } },
  { op: 'within', defaults: { bbox: '' } },
  { op: 'roll', defaults: { roll: null } },
  { op: 'offline', defaults: { value: true } },
  { op: 'folder', defaults: { root: null, path: '', recursive: false } },
  { op: 'origin', defaults: { origin: 'shotwell', device: null } },
];
export const RULE_OPS = RULES.map((r) => r.op);

export const TEXT_FIELDS = ['any', 'title', 'comment', 'tag', 'event_name', 'file_name', 'person', 'place'];
export const TEXT_MODES = ['contains', 'is_exactly', 'starts_with', 'ends_with', 'does_not_contain', 'is_set', 'is_not_set'];
export const KINDS = ['photo', 'video', 'raw'];
export const FORMATS = ['jpeg', 'raw', 'png', 'tiff', 'bmp', 'gif', 'webp', 'heif', 'avif', 'mp4', 'mov', 'avi', 'mts', 'mkv', 'webm', '3gp', 'other'];
export const CMPS = ['eq', 'gte', 'lte'];
export const DATE_CMPS = ['on', 'after', 'before', 'between', 'unset'];
export const CHANGES = ['edits', 'edited_version'];
export const GROUP_MODES = ['all', 'any', 'none'];

let nextKey = 1;
const key = () => `n${nextKey++}`;

export function newRule(op = 'text') {
  const def = RULES.find((r) => r.op === op) ?? RULES[0];
  return { type: 'rule', key: key(), op: def.op, ...structuredClone(def.defaults) };
}

export function newGroup(mode = 'all', items = []) {
  return { type: 'group', key: key(), mode, items };
}

/** Builder tree → SearchQuery. */
export function toAst(node) {
  if (node.type === 'group') {
    const of = node.items.map(toAst);
    if (node.mode === 'none') return { op: 'not', of: { op: 'any', of } };
    return { op: node.mode, of };
  }
  const { type, key: _k, op, ...fields } = node;
  switch (op) {
    case 'text': {
      const out = { op, field: fields.field, mode: fields.mode };
      if (fields.mode !== 'is_set' && fields.mode !== 'is_not_set') out.value = fields.value ?? '';
      return out;
    }
    case 'kind': return { op, kind: fields.kind };
    case 'format': return { op, format: fields.format };
    case 'flagged':
    case 'modified':
    case 'offline':
    case 'has_location': return { op, value: !!fields.value };
    case 'folder': return { op, root: fields.root === null || fields.root === undefined ? null : Number(fields.root), path: String(fields.path ?? ''), recursive: !!fields.recursive };
    case 'origin': {
      // `device` only with origin `device` (the server refuses it otherwise).
      const out = { op, origin: fields.origin };
      if (fields.origin === 'device' && fields.device !== null && fields.device !== undefined) out.device = Number(fields.device);
      return out;
    }
    case 'modified_by': return { op, change: fields.change, value: !!fields.value };
    case 'rating': return { op, cmp: fields.cmp, value: Number(fields.value) };
    case 'taken': {
      const out = { op, cmp: fields.cmp };
      if (fields.cmp !== 'unset') out.date = fields.date;
      if (fields.cmp === 'between') out.until = fields.until;
      return out;
    }
    case 'tag': return { op, tag: Number(fields.tag), descendants: fields.descendants !== false };
    case 'event': return { op, event: Number(fields.event) };
    case 'person': return { op, person: Number(fields.person) };
    case 'place': return { op, place: Number(fields.place) };
    case 'roll': return { op, roll: Number(fields.roll) };
    case 'within': return { op, bbox: fields.bbox };
    case 'untagged':
    case 'no_event': return { op };
    default: return { op };
  }
}

/** SearchQuery → builder tree (always a group at the top). */
export function fromAst(q) {
  const node = parse(q);
  return node.type === 'group' ? node : newGroup('all', [node]);
}

function parse(q) {
  if (!q || typeof q !== 'object') return newGroup('all', []);
  if (q.op === 'all' || q.op === 'any') return newGroup(q.op, (q.of ?? []).map(parse));
  if (q.op === 'not') {
    const inner = q.of;
    if (inner?.op === 'any') return newGroup('none', (inner.of ?? []).map(parse));
    return newGroup('none', [parse(inner)]);
  }
  const def = RULES.find((r) => r.op === q.op);
  if (!def) return newGroup('all', []);
  const { op, ...fields } = q;
  return { type: 'rule', key: key(), op, ...structuredClone(def.defaults), ...fields };
}

/** Problems of a builder tree that the server would reject: [{ key, problem }]. */
export function validate(node, out = []) {
  if (node.type === 'group') {
    for (const it of node.items) validate(it, out);
    return out;
  }
  const bad = (problem) => out.push({ key: node.key, problem });
  switch (node.op) {
    case 'taken':
      if (node.cmp !== 'unset' && !node.date) bad('date');
      if (node.cmp === 'between' && (!node.until || (node.date && node.until < node.date))) bad('until');
      break;
    case 'tag': if (!node.tag) bad('tag'); break;
    case 'event': if (!node.event) bad('event'); break;
    case 'person': if (!node.person) bad('person'); break;
    case 'place': if (!node.place) bad('place'); break;
    case 'roll': if (!node.roll) bad('roll'); break;
    case 'folder': if (!node.root || !validFolderPath(node.path)) bad('folder'); break;
    case 'origin':
      if (!ORIGINS.includes(node.origin) || (node.device != null && (node.origin !== 'device' || !(Number.isSafeInteger(node.device) && node.device > 0)))) bad('origin');
      break;
    case 'within': if (!parseBbox(node.bbox)) bad('bbox'); break;
    case 'text':
      if (node.mode !== 'is_set' && node.mode !== 'is_not_set' && !String(node.value ?? '').trim()) bad('value');
      break;
    default:
      break;
  }
  return out;
}

/** A folder path the server accepts: relative, no empty segments ('' = the root). */
export function validFolderPath(p) {
  return typeof p === 'string' && !p.startsWith('/') && !p.endsWith('/') && !p.includes('//') && [...p].length <= 1024;
}

/** "min_lon,min_lat,max_lon,max_lat" → numbers, or null when malformed. */
export function parseBbox(s) {
  const parts = String(s ?? '').split(',').map((x) => Number(x.trim()));
  if (parts.length !== 4 || parts.some((n) => !Number.isFinite(n))) return null;
  const [a, b, c, d] = parts;
  if (a < -180 || c > 180 || b < -90 || d > 90 || b > d) return null;
  return parts;
}
