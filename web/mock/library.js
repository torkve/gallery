// Mock mode for package 8b: a generated, stateful library behind /media, /media/buckets,
// /media/{id} (generated ids), PATCH, bulk/trash/restore/purge, /rolls, /changes and
// /export — enough items to exercise the virtualised grid.
//
//   /?mock=1                    2 500 items (default)
//   /?mock=1&mock_items=50000   any number up to 200 000 (remembered for the tab)
//
// Generated ids start at 100001 (the API-example ids and package 8d's fixtures —
// 1201, 2001…, 3000…, 4000… — stay with mock-8d.js / the examples). Requests filtered
// by person/bbox/place are left to mock-8d.js. Mutations persist in sessionStorage
// and are reported through /changes. Duplicates (POST /media/{id}/duplicate) get
// ids after the generated ones.
//
// Folders: two library roots. Root 1 holds the dated items in `YYYY/MM` and the
// undated ones in the root itself; root 2 (every 13th item) holds "Дача & друзья
// #1 (50%)" and its subfolder "Лето 2024" (names that need URL escaping).
// GET /media/folders, the folder_root/folder/subfolders and offline filters and the
// `folder` / `offline` SearchQuery criteria follow docs/API.md, as do GET
// /media/origins, the origin / origin_device filters and the `origin` criterion
// (derived from each item's roll; rolls 3 and 5 come from phone 3). Bulk `enhance`
// queues (the items change shortly after, reported through /changes) and
// `set_adjustments` applies at once; both skip videos (`skipped`).
//
// Test hooks: requestLog() lists the mutating /media requests seen by this page
// ({ method, path, body }); readLog() the GET requests ({ path, query }).

const KEY = 'gallery.mockLibrary';
const BASE_ID = 100000;
const DEFAULT_ITEMS = 2500;

let lib = null; // { n, items: [], byId: Map, rolls }
let st = null; // { n, over: {id: patch}, purged: [], log: [{seq, id, op, at}], seq, dups: [item] }
const requests = [];
const reads = [];
const ROOT2_DIR = 'Дача & друзья #1 (50%)';
const ROOT2_SUB = `${ROOT2_DIR}/Лето 2024`;

/** Mutating /media requests seen in this page (tests). */
export function requestLog() {
  return requests.slice();
}

/** GET requests seen in this page, newest last ({ path, query: URLSearchParams string }; tests). */
export function readLog() {
  return reads.slice();
}

function lcg(seed) {
  let s = seed >>> 0;
  return () => {
    s = (s * 1664525 + 1013904223) >>> 0;
    return s / 4294967296;
  };
}

function pad(n, w = 2) {
  return String(n).padStart(w, '0');
}

function isoZ(ms) {
  return new Date(ms).toISOString().replace(/\.\d{3}Z$/, 'Z');
}

function localOf(ms, offsetMin) {
  const d = new Date(ms + offsetMin * 60000);
  return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}T${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}:${pad(d.getUTCSeconds())}`;
}

const SHAPES = [[4000, 3000], [3000, 4000], [6000, 4000], [4000, 6000], [4032, 3024], [3024, 4032], [3000, 3000], [8000, 2400], [1600, 4000]];
const TITLES = ['Белые ночи', 'Дача', 'Sunset', 'Морской берег', 'Birthday', 'Прогулка', 'Snow', 'Lisbon tram', null, null, null, null, null, null, null, null];

/** `_root` / `_folder` (directory relative to the root) of a generated item. */
function folderOf(id, local) {
  if (id % 13 === 0) return { _root: 2, _folder: id % 2 ? ROOT2_DIR : ROOT2_SUB };
  return { _root: 1, _folder: local ? `${local.slice(0, 4)}/${local.slice(5, 7)}` : '' };
}

/** Whether a directory is `dir` itself or (with `sub`) below it. */
function inFolder(folder, dir, sub) {
  if (folder === dir) return true;
  return !!sub && (dir === '' || folder.startsWith(`${dir}/`));
}

function generate(n) {
  const rnd = lcg(20240630);
  const items = [];
  // Walk back in time from 2024-06-30 18:00 Moscow time, in shooting days.
  let t = Date.UTC(2024, 5, 30, 15, 0, 0);
  let event = 500;
  let dayLeft = 0;
  let offset = 180;
  for (let i = 0; i < n; i++) {
    if (dayLeft <= 0) {
      // A new shooting day: a gap of 1…20 days (sometimes months).
      const gapDays = rnd() < 0.05 ? 30 + Math.floor(rnd() * 90) : 1 + Math.floor(rnd() * 20);
      t -= gapDays * 86400000 + Math.floor(rnd() * 6) * 3600000;
      dayLeft = 1 + Math.floor(rnd() ** 2 * 80);
      event += 1;
      offset = rnd() < 0.15 ? (rnd() < 0.5 ? 0 : 60) : 180;
    }
    dayLeft -= 1;
    t -= Math.floor(5000 + rnd() * 600000);
    const id = BASE_ID + 1 + i;
    const video = rnd() < 0.06;
    const raw = !video && rnd() < 0.1;
    const heic = !video && !raw && rnd() < 0.08;
    const shape = video ? (rnd() < 0.7 ? [1920, 1080] : [1080, 1920]) : SHAPES[Math.floor(rnd() * SHAPES.length)];
    const undated = rnd() < 0.008;
    const rating = rnd() < 0.55 ? 0 : rnd() < 0.05 ? -1 : 1 + Math.floor(rnd() * 5);
    items.push({
      id,
      kind: video ? 'video' : 'photo',
      format: video ? 'mp4' : raw ? 'raw' : heic ? 'heic' : 'jpeg',
      taken_at: undated ? null : { utc: isoZ(t), offset_min: offset, local: localOf(t, offset) },
      width: shape[0],
      height: shape[1],
      rating,
      flagged: rnd() < 0.05,
      hidden: rnd() < 0.015,
      trashed_at: rnd() < 0.01 ? isoZ(Date.UTC(2024, 6, 1)) : null,
      offline: rnd() < 0.003,
      title: TITLES[Math.floor(rnd() * TITLES.length)],
      // Every 17th item belongs to no event (the "No event" bucket).
      event_id: i < 40 ? 77 : id % 17 === 0 ? null : event,
      duration_ms: video ? Math.floor(3000 + rnd() * 120000) : null,
      edits_rev: rnd() < 0.1 ? 1 : 0,
      live: heic && rnd() < 0.5,
      _imported: Date.UTC(2024, 6, 1) - Math.floor(i / 400) * 86400000 * 7,
      _roll: Math.max(1, 6 - Math.floor(i / 400)),
      _tags: [12, 13, 14].filter((tag) => (id + tag) % 5 === 0),
      ...folderOf(id, undated ? null : localOf(t, offset)),
    });
  }
  const rolls = [];
  for (let r = 6; r >= 1; r--) {
    const members = items.filter((it) => it._roll === r);
    if (!members.length) continue;
    rolls.push({ id: r, started_at: isoZ(members[0]._imported), source: r === 1 ? 'shotwell' : r % 2 ? 'device' : 'web', user_id: 1, device_id: r % 2 ? 3 : null, media_count: members.length });
  }
  return { n, items, byId: new Map(items.map((it) => [it.id, it])), rolls };
}

function loadState(query) {
  let saved = null;
  try {
    saved = JSON.parse(sessionStorage.getItem(KEY) ?? 'null');
  } catch {
    saved = null;
  }
  const wanted = Number(query.get('mock_items'));
  const n = Number.isInteger(wanted) && wanted > 0 ? Math.min(wanted, 200000) : saved?.n ?? DEFAULT_ITEMS;
  if (!saved || query.has('mock') || saved.n !== n) {
    saved = { n, over: {}, purged: [], log: [], seq: 1000 };
  }
  return saved;
}

function save() {
  try {
    sessionStorage.setItem(KEY, JSON.stringify(st));
  } catch {
    // Quota: mutations last for this page only.
  }
}

/** Installs the generated library (called by mock.js). */
export function setup(query) {
  st = loadState(query);
  save();
  lib = generate(st.n);
  for (const d of st.dups ?? []) lib.items.push({ ...d });
  // Re-apply mutations.
  const purged = new Set(st.purged);
  lib.items = lib.items.filter((it) => !purged.has(it.id));
  lib.byId = new Map(lib.items.map((it) => [it.id, it])); // incl. the duplicates
  for (const [id, patch] of Object.entries(st.over)) {
    const it = lib.byId.get(Number(id));
    if (it) Object.assign(it, patch);
  }
  lib.byId = new Map(lib.items.map((it) => [it.id, it]));
}

function mine(id) {
  return lib?.byId.has(Number(id));
}

/** Ids of the hidden items of the generated library. */
export function hiddenIds() {
  return lib ? lib.items.filter((it) => it.hidden).map((it) => it.id) : [];
}

/** Whether item `id` is in the generated library. */
export function knows(id) {
  return mine(id);
}

/** Whether item `id` of the generated library is hidden (server: admins only). */
export function isHidden(id) {
  return lib?.byId.get(Number(id))?.hidden === true;
}

function change(id, op) {
  version += 1;
  st.seq += 1;
  st.log.push({ seq: st.seq, entity: 'media', id, op, at: isoZ(Date.now()) });
  if (st.log.length > 2000) st.log.splice(0, st.log.length - 2000);
}

function mutate(id, patch) {
  const it = lib.byId.get(id);
  if (!it) return false;
  Object.assign(it, patch);
  st.over[id] = { ...(st.over[id] ?? {}), ...patch };
  change(id, 'update');
  return true;
}

// ---------------------------------------------------------------- queries

function bool(v) {
  return v === 'true' || v === '1';
}

/** Local capture day "YYYY-MM-DD" of an item, or null. */
function dayOf(it) {
  return it.taken_at ? it.taken_at.local.slice(0, 10) : null;
}

/** Evaluates a SearchQuery AST (the subset the generated items can answer). */
function evalQuery(n, it) {
  if (!n || typeof n !== 'object') return true;
  const cmpNum = (v, c, x) => (c === 'eq' ? v === x : c === 'lte' ? v <= x : v >= x);
  switch (n.op) {
    case 'all': return (n.of ?? []).every((x) => evalQuery(x, it));
    case 'any': return (n.of ?? []).some((x) => evalQuery(x, it));
    case 'not': return !evalQuery(n.of, it);
    case 'no_event': return !it.event_id;
    case 'event': return it.event_id === n.event;
    case 'has_location': return !n.value; // generated items carry no location
    case 'modified': return (it.edits_rev > 0) === !!n.value;
    case 'rating': return cmpNum(it.rating, n.cmp, Number(n.value));
    case 'flagged': return it.flagged === !!n.value;
    case 'kind': return n.kind === 'raw' ? it.format === 'raw' : it.kind === n.kind;
    case 'format': return it.format === n.format;
    case 'tag': return it._tags.includes(n.tag);
    case 'untagged': return !it._tags.length;
    case 'roll': return it._roll === n.roll;
    case 'offline': return !!it.offline === !!n.value;
    case 'folder': return it._root === n.root && inFolder(it._folder, n.path ?? '', !!n.recursive);
    case 'origin': {
      const o = originOf(it);
      return o.source === n.origin && (n.device == null || o.device?.id === n.device);
    }
    case 'text': return (it.title ?? '').toLowerCase().includes(String(n.value ?? '').toLowerCase());
    case 'taken': {
      const d = dayOf(it);
      if (n.cmp === 'unset') return d === null;
      if (d === null) return false;
      if (n.cmp === 'on') return d === n.date;
      if (n.cmp === 'after') return d > n.date;
      if (n.cmp === 'before') return d < n.date;
      return d >= n.date && d <= n.until;
    }
    default: return true;
  }
}

/** Paired phones the generated rolls name (`import_rolls.device_id`). */
const DEVICES = { 3: { id: 3, name: 'Pixel 8', revoked: false } };
const ORIGINS = ['shotwell', 'device', 'web', 'cli', 'reconcile', 'other'];

/** Where an item was imported from (MediaDetail.origin), derived from its roll. */
function originOf(it) {
  const roll = it._roll == null ? null : lib.rolls.find((r) => r.id === it._roll);
  if (!roll) return { source: 'other', device: null };
  const device = roll.source === 'device' && roll.device_id != null ? DEVICES[roll.device_id] ?? null : null;
  return { source: roll.source, device };
}

function matcher(q) {
  const trash = bool(q.get('trash'));
  const hidden = q.get('hidden') === 'only' ? 'only' : bool(q.get('hidden'));
  const flagged = q.has('flagged') ? bool(q.get('flagged')) : null;
  const rmin = q.has('rating_min') ? Number(q.get('rating_min')) : null;
  const kind = q.get('kind');
  const event = q.has('event') ? Number(q.get('event')) : null;
  const roll = q.has('roll') ? Number(q.get('roll')) : null;
  const tag = q.has('tag') ? Number(q.get('tag')) : null;
  const search = q.has('search') ? Number(q.get('search')) : null;
  const from = q.has('from') ? Date.parse(q.get('from')) : null;
  const to = q.has('to') ? Date.parse(q.get('to')) : null;
  const undated = q.has('undated') ? bool(q.get('undated')) : null;
  const localFrom = q.get('local_from');
  const localTo = q.get('local_to');
  const offline = q.has('offline') ? bool(q.get('offline')) : null;
  const folderRoot = q.has('folder_root') ? Number(q.get('folder_root')) : null;
  const folder = q.get('folder') ?? '';
  const subfolders = bool(q.get('subfolders'));
  const origin = q.get('origin');
  const originDevice = q.has('origin_device') ? Number(q.get('origin_device')) : null;
  let ast = null;
  if (q.has('query')) {
    try {
      ast = JSON.parse(q.get('query'));
    } catch {
      ast = { op: 'invalid' };
    }
  }
  const text = (q.get('q') ?? '').toLowerCase();
  return (it) => {
    if (trash ? !it.trashed_at : it.trashed_at) return false;
    if (hidden === 'only' ? !it.hidden : !hidden && it.hidden) return false;
    if (flagged !== null && it.flagged !== flagged) return false;
    if (rmin !== null && it.rating < rmin) return false;
    if (kind === 'video' && it.kind !== 'video') return false;
    if (kind === 'photo' && it.kind !== 'photo') return false;
    if (kind === 'raw' && it.format !== 'raw') return false;
    if (event !== null && it.event_id !== event) return false;
    if (roll !== null && it._roll !== roll) return false;
    if (tag !== null && !it._tags.includes(tag)) return false;
    if (search !== null && it.id % 3 !== search % 3) return false;
    if (text && !(it.title ?? '').toLowerCase().includes(text)) return false;
    if (undated !== null && !it.taken_at !== undated) return false;
    if (offline !== null && !!it.offline !== offline) return false;
    if (folderRoot !== null && (it._root !== folderRoot || !inFolder(it._folder, folder, subfolders))) return false;
    if (origin || originDevice !== null) {
      const o = originOf(it);
      if (origin && o.source !== origin) return false;
      if (originDevice !== null && (o.source !== 'device' || o.device?.id !== originDevice)) return false;
    }
    if (localFrom || localTo) {
      const d = dayOf(it);
      if (d === null || (localFrom && d < localFrom) || (localTo && d >= localTo)) return false;
    }
    if (from !== null || to !== null) {
      if (!it.taken_at) return false;
      const ms = Date.parse(it.taken_at.utc);
      if (from !== null && ms < from) return false;
      if (to !== null && ms >= to) return false;
    }
    if (ast && !evalQuery(ast, it)) return false;
    return true;
  };
}

function sortKey(sort) {
  switch (sort) {
    case 'imported':
      return (it) => it._imported;
    case 'title':
      return (it) => (it.title || `IMG_${it.id}.JPG`).toLowerCase();
    case 'rating':
      return (it) => it.rating;
    case 'file_name':
      return (it) => `img_${it.id}.jpg`;
    default:
      return (it) => (it.taken_at ? Date.parse(it.taken_at.utc) : null);
  }
}

function cmp(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

function encodeCursor(o) {
  return btoa(JSON.stringify(o)).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

function decodeCursor(s) {
  try {
    return JSON.parse(atob(s.replace(/-/g, '+').replace(/_/g, '/')));
  } catch {
    return null;
  }
}

function summary(it) {
  const out = {};
  for (const k of Object.keys(it)) if (!k.startsWith('_')) out[k] = it[k];
  return out;
}

const streamProbes = new Map(); // media id → /stream probes seen (this page)
const sortCache = new Map(); // `${sort}|${order}` → { version, rows }
let version = 0;

/** All items in listing order: keyed rows (by key, id), then key-less rows (by id). */
function sorted(sort, order, key, dir) {
  const ck = `${sort}|${order}`;
  const hit = sortCache.get(ck);
  if (hit && hit.version === version) return hit.rows;
  const rows = lib.items.map((it) => ({ k: key(it), id: it.id, it }));
  rows.sort((a, b) => {
    if (a.k === null && b.k === null) return dir * (a.id - b.id);
    if (a.k === null) return 1;
    if (b.k === null) return -1;
    return dir * (cmp(a.k, b.k) || a.id - b.id);
  });
  sortCache.set(ck, { version, rows });
  return rows;
}

function list(q) {
  const sort = q.get('sort') || 'taken';
  const order = q.get('order') || (sort === 'taken' || sort === 'imported' ? 'desc' : 'asc');
  const limit = Math.max(1, Math.min(500, Number(q.get('limit') ?? 100) || 100));
  const key = sortKey(sort);
  const dir = order === 'desc' ? -1 : 1;
  const match = matcher(q);
  const rows = sorted(sort, order, key, dir).filter((r) => match(r.it));
  let start = 0;
  if (q.get('cursor')) {
    const c = decodeCursor(q.get('cursor'));
    if (!c || c.s !== sort || c.o !== order) return { error: true };
    start = rows.findIndex((r) => {
      if (c.k === null) return r.k === null && dir * (r.id - c.id) > 0;
      if (r.k === null) return true;
      const d = dir * (cmp(r.k, c.k) || r.id - c.id);
      return d > 0;
    });
    if (start < 0) start = rows.length;
  }
  const page = rows.slice(start, start + limit);
  const more = start + limit < rows.length;
  const last = page[page.length - 1];
  return {
    items: page.map((r) => summary(r.it)),
    next: more && last ? encodeCursor({ s: sort, o: order, k: last.k, id: last.id }) : null,
  };
}

function buckets(q) {
  const by = q.get('by') === 'day' ? 'day' : 'month';
  const len = by === 'day' ? 10 : 7;
  const match = matcher(q);
  const counts = new Map();
  for (const it of lib.items) {
    if (!match(it)) continue;
    const k = it.taken_at ? it.taken_at.local.slice(0, len) : null;
    counts.set(k, (counts.get(k) ?? 0) + 1);
  }
  const keys = [...counts.keys()].filter((k) => k !== null).sort().reverse();
  const out = keys.map((k) => ({ key: k, count: counts.get(k) }));
  if (counts.has(null)) out.push({ key: null, count: counts.get(null) });
  return { by, buckets: out };
}

/** GET /media/folders: matching directories, their ancestors and every root, pre-order. */
function folders(q) {
  const match = matcher(q);
  const direct = new Map(); // "root\0path" → count
  const k = (root, path) => `${root}\u0000${path}`;
  for (const it of lib.items) if (match(it)) direct.set(k(it._root, it._folder), (direct.get(k(it._root, it._folder)) ?? 0) + 1);
  const rows = new Map();
  for (const root of [1, 2]) rows.set(k(root, ''), { root, path: '', count: 0, total: 0 });
  for (const [key, count] of direct) {
    const [r, path] = key.split('\u0000');
    const root = Number(r);
    const segs = path ? path.split('/') : [];
    for (let i = 0; i <= segs.length; i++) {
      const p = segs.slice(0, i).join('/');
      if (!rows.has(k(root, p))) rows.set(k(root, p), { root, path: p, count: 0, total: 0 });
      const row = rows.get(k(root, p));
      row.total += count;
      if (i === segs.length) row.count += count;
    }
  }
  const segCmp = (a, b) => {
    const x = a ? a.split('/') : [];
    const y = b ? b.split('/') : [];
    for (let i = 0; i < Math.min(x.length, y.length); i++) if (x[i] !== y[i]) return x[i] < y[i] ? -1 : 1;
    return x.length - y.length;
  };
  return { folders: [...rows.values()].sort((a, b) => a.root - b.root || segCmp(a.path, b.path)) };
}

/** GET /media/origins: matching items per origin (per phone), in MediaOrigin order. */
function origins(q) {
  const match = matcher(q);
  const rows = new Map();
  for (const it of lib.items) {
    if (!match(it)) continue;
    const o = originOf(it);
    const k = `${o.source}:${o.device?.id ?? ''}`;
    if (!rows.has(k)) rows.set(k, { origin: o.source, device: o.device, count: 0 });
    rows.get(k).count++;
  }
  const order = (r) => ORIGINS.indexOf(r.origin) * 1e6 + (r.device?.id ?? 0);
  return { origins: [...rows.values()].sort((a, b) => order(a) - order(b)) };
}

function detail(it) {
  const d = summary(it);
  const name = `IMG_${it.id}.${it.format === 'raw' ? 'NEF' : it.format === 'heic' ? 'HEIC' : it.kind === 'video' ? 'MP4' : 'JPG'}`;
  const day = it._folder ?? 'undated';
  const files = [{ id: null, role: 'master', file_name: name, rel_path: day ? `${day}/${name}` : name, size: 2000000 + (it.id % 9000) * 1000, format: it.format, width: it.width, height: it.height, sha256: null, current: it.format !== 'raw' }];
  if (it.format === 'raw') {
    const jpg = name.replace('.NEF', '.JPG');
    files.push({ id: it.id * 10 + 1, role: 'raw_development', file_name: jpg, rel_path: day ? `${day}/${jpg}` : jpg, size: 6000000, format: 'jpeg', width: it.width, height: it.height, sha256: null, developer: 'camera', current: (it._developer ?? 'camera') === 'camera' });
  }
  if (it._current !== undefined) {
    // A version chosen with PATCH current_file (null = the master).
    for (const f of files) f.current = it._current === null ? f.role === 'master' : f.id === it._current;
  }
  if (it.live) {
    const mov = name.replace('.HEIC', '.MOV');
    files.push({ id: it.id * 10 + 2, role: 'live_movie', file_name: mov, rel_path: day ? `${day}/${mov}` : mov, size: 3000000, format: 'mov', width: 1440, height: 1080, sha256: null, current: false });
  }
  return {
    ...d,
    file_name: name,
    size: files[0].size,
    orientation: 1,
    comment: it._comment ?? null,
    imported_at: isoZ(it._imported),
    file_mtime: it.taken_at?.utc ?? null,
    import_roll_id: it._roll,
    origin: originOf(it),
    exif: it.kind === 'video' ? null : { camera_make: 'NIKON CORPORATION', camera_model: 'NIKON D750', lens: '24.0-120.0 mm f/4.0', iso: 200, aperture: 8.0, shutter_s: 0.004, focal_mm: 35.0 },
    location: null,
    place: null,
    event: it.event_id ? { id: it.event_id, name: it.event_id === 77 ? 'Белые ночи' : `Event ${it.event_id}` } : null,
    tags: it._tags.map((id) => ({ id, name: `Tag ${id}`, path: `Albums/Tag ${id}` })),
    faces: [],
    files,
    edits: null,
    developer: it.format === 'raw' ? it._developer ?? 'camera' : null,
  };
}

function parseTakenAt(t) {
  if (!t?.local || !/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}$/.test(t.local)) return null;
  const off = Number.isInteger(t.offset_min) ? t.offset_min : 180;
  const ms = Date.parse(`${t.local}Z`) - off * 60000;
  return { utc: isoZ(ms), offset_min: off, local: t.local };
}

function shifted(t, seconds) {
  if (!t) return null;
  const ms = Date.parse(t.utc) + seconds * 1000;
  return { utc: isoZ(ms), offset_min: t.offset_min, local: localOf(ms, t.offset_min ?? 0) };
}

function applyBulk(id, op, args) {
  const it = lib.byId.get(id);
  if (!it) return false;
  switch (op) {
    case 'set_rating':
      return mutate(id, { rating: args.rating });
    case 'set_flagged':
      return mutate(id, { flagged: !!args.flagged });
    case 'set_hidden':
      return mutate(id, { hidden: !!args.hidden });
    case 'set_title':
      return mutate(id, { title: args.title ?? null });
    case 'set_comment':
      return mutate(id, { _comment: args.comment ?? null });
    case 'set_taken_at':
      return mutate(id, { taken_at: parseTakenAt(args.taken_at) });
    case 'shift_taken_at':
      return mutate(id, { taken_at: shifted(it.taken_at, Number(args.seconds) || 0) });
    case 'set_event':
      return mutate(id, { event_id: args.event ?? null });
    case 'add_tags':
      return mutate(id, { _tags: [...new Set([...it._tags, ...(args.tags ?? [])])] });
    case 'remove_tags':
      return mutate(id, { _tags: it._tags.filter((x) => !(args.tags ?? []).includes(x)) });
    case 'rotate':
      return mutate(id, { width: it.height, height: it.width, edits_rev: it.edits_rev + 1 });
    case 'flip':
    case 'revert_edits':
      return mutate(id, { edits_rev: it.edits_rev + 1 });
    case 'set_adjustments':
      return it.kind === 'photo' ? mutate(id, { _adjustments: args.adjustments ?? null, edits_rev: it.edits_rev + 1 }) : false;
    case 'enhance':
      if (it.kind !== 'photo') return false;
      // Queued: the job finishes a moment later (a change on /changes).
      setTimeout(() => {
        const cur = lib.byId.get(id);
        if (!cur) return;
        mutate(id, { _adjustments: { exposure: 0, contrast: 0, saturation: 1, tint: 0, temperature: 0, shadows: 6, highlights: 0, expansion: { black: 4, white: 251 } }, edits_rev: cur.edits_rev + 1 });
        save();
      }, 400);
      return true;
    case 'set_developer':
      return it.format === 'raw' ? mutate(id, { _developer: args.developer, edits_rev: it.edits_rev + 1 }) : false;
    default:
      return mutate(id, {});
  }
}

function zipStub() {
  // An empty ZIP archive (end-of-central-directory record only).
  return new Uint8Array([0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
}

/**
 * Handles a library request; returns a Response or undefined (not ours).
 * @param {{ method: string, path: string, query: URLSearchParams, body: any,
 *           json: (status: number, body: any) => Response, error: Function }} r
 */
export function handle({ method, path, query, body, json, error }) {
  if (!lib) return undefined;
  const key = `${method} ${path}`;
  if (method !== 'GET' && path.startsWith('/media')) requests.push({ method, path, body: body ? structuredClone(body) : null });
  if (method === 'GET') {
    reads.push({ path, query: query.toString() });
    if (reads.length > 2000) reads.splice(0, reads.length - 2000);
  }
  const delegated = query.has('person') || query.has('bbox') || query.has('place');
  let m;
  if ((m = /^GET \/media\/(\d+)\/stream$/.exec(key))) {
    // The first probe of an item finds the movie still being prepared (503 +
    // Retry-After, like the server while it transcodes); later probes succeed.
    const id = Number(m[1]);
    const n = (streamProbes.get(id) ?? 0) + 1;
    streamProbes.set(id, n);
    if (n === 1) return json(503, { error: { code: 'derivative_unavailable', message: 'mock: preparing a playable copy' } }, { 'Retry-After': '1' });
    return new Response(new Uint8Array([0]), { status: 206, headers: { 'Content-Type': 'video/mp4', 'Content-Range': 'bytes 0-0/3000000' } });
  }
  if ((key === 'GET /media' || key === 'GET /media/buckets') && query.has('query')) {
    try {
      JSON.parse(query.get('query'));
    } catch {
      return error(422, 'validation_failed', 'query: invalid SearchQuery JSON');
    }
  }
  if (key === 'GET /media' && !delegated) {
    const r = list(query);
    if (r.error) return error(400, 'invalid_cursor', 'invalid cursor');
    return json(200, r);
  }
  if (key === 'GET /media/buckets' && !delegated) return json(200, buckets(query));
  if (key === 'GET /media/folders' && !delegated) return json(200, folders(query));
  if (key === 'GET /media/origins' && !delegated) return json(200, origins(query));
  if ((m = /^GET \/media\/(\d+)$/.exec(key)) && mine(m[1])) return json(200, detail(lib.byId.get(Number(m[1]))));
  if ((m = /^PATCH \/media\/(\d+)$/.exec(key)) && mine(m[1])) {
    const id = Number(m[1]);
    const it = lib.byId.get(id);
    const patch = {};
    for (const k of ['title', 'rating', 'flagged', 'hidden']) if (body && k in body) patch[k] = body[k];
    if (body && 'comment' in body) patch._comment = body.comment;
    if (body && 'developer' in body && it.format === 'raw') {
      patch._developer = body.developer;
      patch.edits_rev = it.edits_rev + 1;
    }
    if (body && 'current_file' in body) {
      const ok = detail(it).files.some((f) => (body.current_file === null ? f.role === 'master' : f.id === body.current_file && f.role !== 'live_movie'));
      if (!ok) return error(422, 'validation_failed', 'current_file: not a version of this item');
      patch._current = body.current_file;
      patch.edits_rev = it.edits_rev + 1;
    }
    if (body?.taken_at) {
      const t = parseTakenAt(body.taken_at);
      if (!t) return error(422, 'validation_failed', 'taken_at: invalid');
      patch.taken_at = t;
    }
    mutate(id, patch);
    save();
    return json(200, detail(it));
  }
  const ids = Array.isArray(body?.media) ? body.media.map(Number) : [];
  const own = ids.filter((id) => mine(id));
  if (method === 'POST' && ids.length > 10000) return error(422, 'validation_failed', 'media: at most 10000 ids');
  if (key === 'POST /media/bulk' && own.length) {
    let affected = 0;
    const skipped = [];
    for (const id of own) {
      if (applyBulk(id, body.op, body.args ?? {})) affected += 1;
      else skipped.push(id);
    }
    save();
    // Mixed selections: the rest goes to the other mock handlers.
    if (own.length < ids.length) return undefined;
    // (The ops that skip some kinds report them, like the server.)
    if (skipped.length && (body.op === 'enhance' || body.op === 'set_adjustments')) return json(200, { affected, skipped });
    return json(200, { affected });
  }
  if ((key === 'POST /media/trash' || key === 'POST /media/restore') && own.length) {
    const trashed = key === 'POST /media/trash' ? isoZ(Date.now()) : null;
    let affected = 0;
    for (const id of own) if (mutate(id, { trashed_at: trashed })) affected += 1;
    save();
    return json(200, { affected });
  }
  if ((key === 'POST /media/purge' || key === 'POST /media/remove') && own.length) {
    const set = new Set(own);
    if (key === 'POST /media/purge' && own.some((id) => !lib.byId.get(id)?.trashed_at)) {
      return error(409, 'conflict', 'only trashed items can be purged');
    }
    lib.items = lib.items.filter((it) => !set.has(it.id));
    for (const id of own) {
      lib.byId.delete(id);
      st.purged.push(id);
      delete st.over[id];
      change(id, 'delete');
    }
    save();
    return json(200, { affected: own.length });
  }
  if ((m = /^POST \/media\/(\d+)\/duplicate$/.exec(key)) && mine(m[1])) {
    const src = lib.byId.get(Number(m[1]));
    const id = Math.max(BASE_ID + lib.n, ...(st.dups ?? []).map((d) => d.id)) + 1;
    const copy = { ...src, id, _tags: [...src._tags], edits_rev: 0 };
    st.dups = [...(st.dups ?? []), copy];
    lib.items.push(copy);
    lib.byId.set(id, copy);
    change(id, 'insert');
    save();
    return json(201, detail(copy));
  }
  if (key === 'GET /rolls') {
    if (query.has('cursor')) return json(200, { items: [], next: null });
    return json(200, { items: lib.rolls, next: null });
  }
  if (key === 'GET /changes/head') return json(200, { cursor: st.seq });
  if (key === 'GET /changes') {
    const since = Number(query.get('since') ?? 0) || 0;
    // Ahead of the log (the mock state was reset): the client must reload, like the server.
    if (since > st.seq) return json(200, { items: [], cursor: st.seq, more: false, reset: true });
    const limit = Math.max(1, Math.min(500, Number(query.get('limit') ?? 100) || 100));
    const items = st.log.filter((c) => c.seq > since);
    const page = items.slice(0, limit);
    return json(200, { items: page, cursor: page.length ? page[page.length - 1].seq : Math.max(since, st.seq), more: items.length > limit, reset: false });
  }
  if (key === 'POST /export' && ids.length) {
    return new Response(zipStub(), { status: 200, headers: { 'Content-Type': 'application/zip' } });
  }
  return undefined;
}
