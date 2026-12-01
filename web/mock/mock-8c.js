// Mock mode for package 8c: events, tags, saved searches, duplicates and the upload
// protocol (uploads.js), stateful for the tab (sessionStorage).
//
// Events and tag counts are derived from package 8b's generated library
// (library.js): its items carry event ids (77, 501…) and tag ids (12–14); event and
// tag mutations are applied to those items through 8b's /media/bulk handler, so
// the grids, the viewer and these views stay consistent. The tag tree adds nested,
// Cyrillic, accented and "ё"/"й" names to exercise Unicode-aware matching.
//
// Test hooks (smoke tests import this module in the page): mockLog() lists the
// mutating requests seen; reset8c() restores the initial state.

import * as lib8b from './library.js';
import { handleUploads, resetUploads } from './uploads.js';

const KEY = 'gallery.mock8c';

const TAGS = [
  [1, null, 'Albums'],
  [12, 1, 'Дача'],
  [15, 12, '2024'],
  [13, null, 'Места'],
  [16, 13, 'Санкт-Петербург'],
  [17, 13, 'Ёлкино'],
  [18, 16, 'Петергоф'],
  [14, null, 'Holidays'],
  [19, 14, 'Café de Flore'],
  [20, null, 'Йога'],
  [21, null, 'Люди'],
  [22, 21, 'Анна'],
  [23, 21, 'Иван'],
  [24, null, 'Природа'],
];
const EVENT_NAMES = ['Дача', 'Поездка в Карелию', null, 'Birthday', 'Новый год', null, 'Lisbon', 'Прогулка по Неве', null, 'Свадьба Ивана', 'Ёлки', null];

let st = null;
const log = [];

function initial() {
  return {
    tags: TAGS.map(([id, parent, name]) => ({ id, parent_id: parent, name, created_at: '2023-07-22T09:30:00Z' })),
    nextTag: 100,
    events: {}, // id → { name, comment, primary, created, deleted }
    nextEvent: 9001,
    searches: [{
      id: 4,
      name: 'Лучшее с дачи',
      query: { op: 'all', of: [{ op: 'rating', cmp: 'gte', value: 3 }, { op: 'text', field: 'tag', mode: 'contains', value: 'дача' }] },
      created_at: '2024-05-16T09:30:00Z',
      updated_at: '2024-05-17T08:30:00Z',
    }],
    nextSearch: 10,
  };
}

function load() {
  if (st) return st;
  try {
    st = JSON.parse(sessionStorage.getItem(KEY) ?? 'null');
  } catch {
    st = null;
  }
  if (!st || !Array.isArray(st.tags)) st = initial();
  return st;
}

function save() {
  try {
    sessionStorage.setItem(KEY, JSON.stringify(st));
  } catch {
    // ignore
  }
}

export function setup8c(query) {
  if (query.has('mock')) {
    st = initial();
    save();
    resetUploads();
  } else {
    load();
  }
}

/** Mutating requests seen in this page (tests). */
export function mockLog() {
  return log.slice();
}

/** Back to the initial state (tests). */
export function reset8c() {
  st = initial();
  save();
  resetUploads();
  log.length = 0;
}

const nowZ = () => new Date().toISOString().replace(/\.\d{3}Z$/, 'Z');

// ----------------------------------------------------------------------------- 8b library access

const raw = (status, body) => ({ status, body });
function lib(method, path, query = '', body = null) {
  return lib8b.handle({ method, path, query: new URLSearchParams(query), body, json: raw, error: (status, code) => ({ status, body: { error: { code } } }) });
}

/** All non-trashed summaries of the generated library; `hidden: false` leaves hidden
 * items out (event and tag counts never include them, as on the server). */
function allItems({ hidden = true } = {}) {
  const out = [];
  let cursor = '';
  for (let guard = 0; guard < 1000; guard++) {
    const r = lib('GET', '/media', `limit=500${hidden ? '&hidden=true' : ''}${cursor ? `&cursor=${encodeURIComponent(cursor)}` : ''}`);
    if (!r?.body?.items) break;
    out.push(...r.body.items);
    if (!r.body.next) break;
    cursor = r.body.next;
  }
  return out;
}

function bulk(media, op, args) {
  if (!media.length) return 0;
  const r = lib('POST', '/media/bulk', '', { media, op, args });
  return r?.body?.affected ?? 0;
}

function tagsOf(id) {
  const r = lib('GET', `/media/${id}`);
  return (r?.body?.tags ?? []).map((x) => x.id);
}

// ----------------------------------------------------------------------------- events

function eventMeta(id) {
  const s = load();
  return s.events[id] ?? null;
}

function eventName(id) {
  const m = eventMeta(id);
  if (m && 'name' in m) return m.name;
  if (id === 77) return 'Белые ночи';
  return EVENT_NAMES[id % EVENT_NAMES.length];
}

/** Events of the generated library; `items` leaves hidden members out unless
 * `withHidden` (an event of hidden members only stays listed, with zero counts). */
function eventsIndex(withHidden = false) {
  const byId = new Map();
  for (const it of allItems()) {
    if (!it.event_id) continue;
    let e = byId.get(it.event_id);
    if (!e) {
      e = { id: it.event_id, items: [] };
      byId.set(it.event_id, e);
    }
    if (withHidden || !it.hidden) e.items.push(it);
  }
  const s = load();
  for (const [id, m] of Object.entries(s.events)) {
    if (m.created && !m.deleted && !byId.has(Number(id))) byId.set(Number(id), { id: Number(id), items: [] });
  }
  return byId;
}

function eventInfo(e) {
  const m = eventMeta(e.id) ?? {};
  const dated = e.items.filter((it) => it.taken_at).map((it) => it.taken_at.utc).sort();
  const primary = m.primary && e.items.some((it) => it.id === m.primary) ? m.primary : e.items[0]?.id ?? null;
  return {
    id: e.id,
    name: eventName(e.id),
    comment: m.comment ?? null,
    primary_media_id: primary,
    start: dated[0] ?? null,
    end: dated[dated.length - 1] ?? null,
    media_count: e.items.filter((it) => !it.trashed_at).length,
    auto: !m.created,
    created_at: m.created ?? '2024-05-17T10:30:00Z',
  };
}

function listEvents(q) {
  const text = (q.get('q') ?? '').toLowerCase();
  const all = [...eventsIndex().values()].filter((e) => !eventMeta(e.id)?.deleted).map(eventInfo)
    .filter((e) => !text || (e.name ?? '').toLowerCase().includes(text));
  // Newest first by earliest capture time; `order=asc` oldest first. Events without
  // dated media come last in both directions.
  const dir = q.get('order') === 'asc' ? -1 : 1;
  all.sort((a, b) => (a.start && b.start ? dir * (a.start < b.start ? 1 : a.start > b.start ? -1 : b.id - a.id) : a.start ? -1 : b.start ? 1 : b.id - a.id));
  const limit = Math.max(1, Math.min(500, Number(q.get('limit') ?? 100) || 100));
  const start = Number(q.get('cursor') ?? 0) || 0;
  const page = all.slice(start, start + limit);
  return { items: page, next: start + limit < all.length ? String(start + limit) : null };
}

function membersOf(id) {
  return eventsIndex(true).get(id)?.items.map((it) => it.id) ?? [];
}

function handleEvents(method, path, q, body, json, error) {
  const s = load();
  let m;
  if (method === 'GET' && path === '/events') return json(200, listEvents(q));
  if (method === 'POST' && path === '/events') {
    const id = s.nextEvent++;
    s.events[id] = { name: body?.name ?? null, comment: body?.comment ?? null, created: nowZ() };
    bulk((body?.media ?? []).map(Number), 'set_event', { event: id });
    save();
    return json(201, eventInfo(eventsIndex().get(id) ?? { id, items: [] }));
  }
  if (method === 'POST' && path === '/events/merge') {
    const into = Number(body?.into);
    const all = (body?.events ?? []).map(Number);
    if (!all.includes(into) && !eventsIndex().has(into)) return error(404, 'not_found', 'no such event');
    for (const id of all) {
      if (id === into) continue;
      bulk(membersOf(id), 'set_event', { event: into });
      s.events[id] = { ...(s.events[id] ?? {}), deleted: true };
    }
    save();
    return json(200, eventInfo(eventsIndex().get(into)));
  }
  if ((m = /^\/events\/(\d+)(\/split|\/primary)?$/.exec(path))) {
    const id = Number(m[1]);
    const e = eventsIndex().get(id);
    if (!e || eventMeta(id)?.deleted) return error(404, 'not_found', 'no such event');
    if (method === 'GET' && !m[2]) return json(200, eventInfo(e));
    if (method === 'PATCH' && !m[2]) {
      const meta = { ...(s.events[id] ?? {}) };
      if (body && 'name' in body) meta.name = body.name ? String(body.name).trim() || null : null;
      if (body && 'comment' in body) meta.comment = body.comment ?? null;
      s.events[id] = meta;
      save();
      return json(200, eventInfo(eventsIndex().get(id)));
    }
    if (method === 'DELETE' && !m[2]) {
      bulk(membersOf(id), 'set_event', { event: null });
      s.events[id] = { ...(s.events[id] ?? {}), deleted: true };
      save();
      return json(204, null);
    }
    if (method === 'POST' && m[2] === '/split') {
      const media = (body?.media ?? []).map(Number).filter((x) => membersOf(id).includes(x));
      if (!media.length) return error(422, 'validation_failed', 'media: not members of the event');
      const nid = s.nextEvent++;
      s.events[nid] = { name: body?.name ?? null, created: nowZ() };
      bulk(media, 'set_event', { event: nid });
      save();
      return json(201, eventInfo(eventsIndex().get(nid)));
    }
    if (method === 'POST' && m[2] === '/primary') {
      const mid = Number(body?.media_id);
      if (!membersOf(id).includes(mid)) return error(422, 'validation_failed', 'media_id: not a member');
      s.events[id] = { ...(s.events[id] ?? {}), primary: mid };
      save();
      return json(200, eventInfo(eventsIndex().get(id)));
    }
  }
  return null;
}

// ----------------------------------------------------------------------------- tags

function tagPath(t, byId) {
  const names = [t.name];
  let p = t.parent_id ? byId.get(t.parent_id) : null;
  const seen = new Set();
  while (p && !seen.has(p.id)) {
    seen.add(p.id);
    names.unshift(p.name);
    p = p.parent_id ? byId.get(p.parent_id) : null;
  }
  return names.join('/');
}

function tagInfos() {
  const s = load();
  const byId = new Map(s.tags.map((t) => [t.id, t]));
  const own = new Map();
  const items = allItems({ hidden: false });
  const perItem = new Map();
  for (const it of items) {
    if (it.trashed_at) continue;
    const tags = tagsOf(it.id);
    perItem.set(it.id, tags);
    for (const id of tags) own.set(id, (own.get(id) ?? 0) + 1);
  }
  const within = (id, anc) => {
    let cur = byId.get(id);
    const seen = new Set();
    while (cur && !seen.has(cur.id)) {
      if (cur.id === anc) return true;
      seen.add(cur.id);
      cur = cur.parent_id ? byId.get(cur.parent_id) : null;
    }
    return false;
  };
  const total = new Map();
  for (const [, tags] of perItem) {
    const hit = new Set();
    for (const t of s.tags) if (tags.some((x) => within(x, t.id))) hit.add(t.id);
    for (const id of hit) total.set(id, (total.get(id) ?? 0) + 1);
  }
  // Parents before children.
  const ordered = [];
  const visit = (parent) => {
    for (const t of s.tags.filter((x) => (x.parent_id ?? null) === parent).sort((a, b) => a.id - b.id)) {
      ordered.push(t);
      visit(t.id);
    }
  };
  visit(null);
  return ordered.map((t) => ({ id: t.id, parent_id: t.parent_id ?? null, name: t.name, path: tagPath(t, byId), media_count: own.get(t.id) ?? 0, total_count: total.get(t.id) ?? 0, created_at: t.created_at }));
}

function tagInfo(id) {
  return tagInfos().find((t) => t.id === id) ?? null;
}

function subtree(id) {
  const s = load();
  const out = [id];
  for (let i = 0; i < out.length; i++) for (const t of s.tags) if (t.parent_id === out[i]) out.push(t.id);
  return out;
}

function nameKey(s) {
  return String(s ?? '').trim().toLowerCase();
}

function findChild(parent, name) {
  return load().tags.find((t) => (t.parent_id ?? null) === (parent ?? null) && nameKey(t.name) === nameKey(name)) ?? null;
}

function itemsWithAny(tagIds) {
  const set = new Set(tagIds);
  return allItems().filter((it) => tagsOf(it.id).some((x) => set.has(x))).map((it) => it.id);
}

function handleTags(method, path, q, body, json, error) {
  const s = load();
  let m;
  if (method === 'GET' && path === '/tags') return json(200, { items: tagInfos(), next: null });
  if (method === 'POST' && path === '/tags') {
    let segs;
    let parent = null;
    if (body?.path) segs = String(body.path).split('/').map((x) => x.trim()).filter(Boolean);
    else if (body?.name) {
      segs = [String(body.name).trim()];
      parent = body.parent_id ?? null;
    } else return error(422, 'validation_failed', 'name or path required');
    if (!segs.length || segs.some((x) => x.includes('/'))) return error(422, 'validation_failed', 'bad name');
    let created = false;
    let cur = null;
    for (const seg of segs) {
      let t = findChild(parent, seg);
      if (!t) {
        t = { id: s.nextTag++, parent_id: parent, name: seg, created_at: nowZ() };
        s.tags.push(t);
        created = true;
      }
      cur = t;
      parent = t.id;
    }
    save();
    return json(created ? 201 : 200, tagInfo(cur.id));
  }
  if (method === 'POST' && path === '/tags/merge') {
    const into = Number(body?.into);
    const merging = (body?.tags ?? []).map(Number).filter((x) => x !== into);
    if (!s.tags.some((t) => t.id === into)) return error(404, 'not_found', 'no such tag');
    for (const id of merging) {
      const media = itemsWithAny([id]);
      bulk(media, 'add_tags', { tags: [into] });
      bulk(media, 'remove_tags', { tags: [id] });
      for (const t of s.tags) if (t.parent_id === id) t.parent_id = into;
    }
    s.tags = s.tags.filter((t) => !merging.includes(t.id));
    save();
    return json(200, tagInfo(into));
  }
  if ((m = /^\/tags\/(\d+)(\/attach|\/detach)?$/.exec(path))) {
    const id = Number(m[1]);
    const tag = s.tags.find((t) => t.id === id);
    if (!tag) return error(404, 'not_found', 'no such tag');
    if (method === 'PATCH' && !m[2]) {
      if (body && 'name' in body && body.name !== null) {
        const name = String(body.name).trim();
        if (!name || name.includes('/')) return error(422, 'validation_failed', 'bad name');
        const clash = findChild(tag.parent_id, name);
        if (clash && clash.id !== id) return error(409, 'already_exists', 'a sibling has that name');
        tag.name = name;
      }
      if (body && 'parent_id' in body) {
        const p = body.parent_id === null ? null : Number(body.parent_id);
        if (p !== null && subtree(id).includes(p)) return error(422, 'validation_failed', 'parent inside the tag');
        tag.parent_id = p;
      }
      save();
      return json(200, tagInfo(id));
    }
    if (method === 'DELETE' && !m[2]) {
      const ids = subtree(id);
      bulk(itemsWithAny(ids), 'remove_tags', { tags: ids });
      s.tags = s.tags.filter((t) => !ids.includes(t.id));
      save();
      return json(204, null);
    }
    if (method === 'POST' && m[2]) {
      const media = (body?.media ?? []).map(Number);
      const n = bulk(media, m[2] === '/attach' ? 'add_tags' : 'remove_tags', { tags: [id] });
      return json(200, { affected: n });
    }
  }
  return null;
}

// ----------------------------------------------------------------------------- searches

function handleSearches(method, path, q, body, json, error) {
  const s = load();
  let m;
  if (method === 'GET' && path === '/searches') {
    if (q.has('cursor')) return json(200, { items: [], next: null });
    return json(200, { items: s.searches, next: null });
  }
  if (method === 'POST' && path === '/searches') {
    if (!body?.name || !body?.query) return error(422, 'validation_failed', 'name and query required');
    if (s.searches.some((x) => nameKey(x.name) === nameKey(body.name))) return error(409, 'already_exists', 'name taken');
    const sv = { id: s.nextSearch++, name: String(body.name), query: body.query, created_at: nowZ(), updated_at: nowZ() };
    s.searches.push(sv);
    save();
    return json(201, sv);
  }
  if ((m = /^\/searches\/(\d+)$/.exec(path))) {
    const id = Number(m[1]);
    const sv = s.searches.find((x) => x.id === id);
    if (!sv) return error(404, 'not_found', 'no such search');
    if (method === 'GET') return json(200, sv);
    if (method === 'PATCH') {
      if (body?.name) {
        if (s.searches.some((x) => x.id !== id && nameKey(x.name) === nameKey(body.name))) return error(409, 'already_exists', 'name taken');
        sv.name = String(body.name);
      }
      if (body?.query) sv.query = body.query;
      sv.updated_at = nowZ();
      save();
      return json(200, sv);
    }
    if (method === 'DELETE') {
      s.searches = s.searches.filter((x) => x.id !== id);
      save();
      return json(204, null);
    }
  }
  return null;
}

// ----------------------------------------------------------------------------- batch tags, export tickets

function handleMediaTags(method, path, q, json, error) {
  if (method !== 'GET' || path !== '/media/tags') return null;
  const ids = (q.get('ids') ?? '').split(',').filter(Boolean).map(Number);
  if (!ids.length || ids.some((x) => !Number.isInteger(x) || x < 1)) return error(422, 'validation_failed', 'ids: comma-separated media ids');
  if (ids.length > 500) return error(422, 'validation_failed', 'ids: at most 500');
  const byId = new Map(load().tags.map((x) => [x.id, x]));
  const items = [];
  for (const id of new Set(ids)) {
    const r = lib('GET', `/media/${id}`);
    if (!r || r.status !== 200) continue;
    items.push({
      media_id: id,
      tags: tagsOf(id).filter((tid) => byId.has(tid)).map((tid) => ({ id: tid, name: byId.get(tid).name, path: tagPath(byId.get(tid), byId) })),
    });
  }
  return json(200, { items });
}

/** The server's checks of export options: the field at fault, or null. */
function exportOptionsError(o) {
  if (o == null || typeof o !== 'object' || Array.isArray(o)) return 'options';
  if (o.variant !== undefined && !['original', 'current'].includes(o.variant)) return 'options.variant';
  if (o.format !== undefined && !['jpeg', 'png', 'tiff', 'bmp'].includes(o.format)) return 'options.format';
  for (const k of ['max_dimension', 'max_width', 'max_height']) {
    if (o[k] !== undefined && !(Number.isInteger(o[k]) && o[k] >= 1 && o[k] <= 65535)) return `options.${k}`;
  }
  if (o.quality !== undefined && !(Number.isInteger(o.quality) && o.quality >= 1 && o.quality <= 100)) return 'options.quality';
  if (o.include_metadata !== undefined && typeof o.include_metadata !== 'boolean') return 'options.include_metadata';
  return null;
}

function handleExportTickets(method, path, body, json, error) {
  if (method !== 'POST' || path !== '/export/tickets') return null;
  if (!Array.isArray(body?.media) || !body.media.length) return error(422, 'validation_failed', 'media: must not be empty');
  const bad = exportOptionsError(body.options);
  if (bad) return error(422, 'validation_failed', `${bad}: invalid`);
  const ticket = Array.from(crypto.getRandomValues(new Uint8Array(32)), (b) => b.toString(16).padStart(2, '0')).join('');
  return json(201, { ticket, url: `/api/v1/export/tickets/${ticket}`, expires_at: new Date(Date.now() + 60000).toISOString().replace(/\.\d{3}Z$/, 'Z') });
}

// ----------------------------------------------------------------------------- duplicates

function handleDuplicates(method, path, q, json) {
  if (method !== 'GET' || path !== '/duplicates') return null;
  if (q.has('cursor')) return json(200, { items: [], next: null });
  const groups = [[100003, 100004], [100010, 100011, 100012], [100020, 100021]];
  const items = [];
  for (const ids of groups) {
    const media = ids.map((id) => lib('GET', `/media/${id}`)?.body).filter((d) => d && !d.trashed_at);
    if (media.length > 1) {
      items.push({
        hash: `${String(ids[0]).padStart(8, '0')}${'ab'.repeat(28)}`,
        media: media.map((d) => ({ id: d.id, kind: d.kind, format: d.format, taken_at: d.taken_at, width: d.width, height: d.height, rating: d.rating, flagged: d.flagged, hidden: d.hidden, trashed_at: d.trashed_at, offline: d.offline, title: d.title, event_id: d.event_id, duration_ms: d.duration_ms, edits_rev: d.edits_rev, live: d.live })),
      });
    }
  }
  return json(200, { items, next: null });
}

/**
 * Handles an 8c request, or returns null.
 * ctx: { method, path, query, body, init, json, error }
 */
export async function handle(ctx) {
  const { method, path, query, body, json, error } = ctx;
  const mutating = method !== 'GET' && method !== 'HEAD';
  const r = (await handleUploads(ctx))
    ?? (path.startsWith('/events') ? handleEvents(method, path, query, body, json, error) : null)
    ?? (path.startsWith('/tags') ? handleTags(method, path, query, body, json, error) : null)
    ?? (path.startsWith('/searches') ? handleSearches(method, path, query, body, json, error) : null)
    ?? handleDuplicates(method, path, query, json)
    ?? handleMediaTags(method, path, query, json, error)
    ?? handleExportTickets(method, path, body, json, error);
  if (r && mutating && !path.startsWith('/uploads')) {
    log.push({ method, path, body });
    if (log.length > 500) log.shift();
  }
  return r;
}
