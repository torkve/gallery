// Mock mode for package 8d (editor, people/faces, map/places) — stateful handlers
// mock.js consults before its generic example lookup, plus URL rewrites for media
// images, face crops and map tiles. State survives reloads in sessionStorage.
//
// Fixtures:
//   media 1201     the API example: a RAW with a development, edited (crop, straighten,
//                  red-eye, orientation 6, colour)
//   media 2001…8   unedited 6000 × 4000 photos with EXIF orientation 1…8 (their
//                  previews are /mock/photo-o<N>.svg, oriented as the server would)
//   media 2009     an edited JPEG (its /original is the raw-orientation photo)
//   media 3000+    photos of people (faces), located photos for the map
//   people 5–8, clusters 19–21, suggestions; places RU/GE/PT; ~300 located items

import { fromEdits } from '../js/views/editor/model.js';
import { pipeline, swapsDimensions } from '../js/views/editor/geometry.js';

const KEY = 'gallery.mock8d';
const EXAMPLE_FACE_BOX = { x: 0.42, y: 0.18, w: 0.12, h: 0.16 };

// ---------------------------------------------------------------- deterministic data
function lcg(seed) {
  let s = seed >>> 0;
  return () => {
    s = (s * 1664525 + 1013904223) >>> 0;
    return s / 4294967296;
  };
}

const CITIES = [
  // id, name, ru, admin1 id, country id, lat, lon, spread, n
  [17, 'Saint Petersburg', 'Санкт-Петербург', 16, 1, 59.9386, 30.3141, 0.08, 120],
  [18, 'Moscow', 'Москва', 15, 1, 55.7558, 37.6173, 0.1, 70],
  [19, 'Sochi', 'Сочи', 14, 1, 43.5855, 39.7231, 0.05, 25],
  [27, 'Tbilisi', 'Тбилиси', 26, 2, 41.7151, 44.8271, 0.05, 40],
  [37, 'Lisbon', 'Лиссабон', 36, 3, 38.7223, -9.1393, 0.04, 30],
  [38, 'Porto', 'Порту', 35, 3, 41.1579, -8.6291, 0.03, 15],
];
const ADMIN1 = [
  [14, 'Krasnodar Krai', 'Краснодарский край', 1],
  [15, 'Moscow', 'Москва', 1],
  [16, 'St.-Petersburg', 'Санкт-Петербург', 1],
  [26, 'Tbilisi', 'Тбилиси', 2],
  [35, 'Porto', 'Порту', 3],
  [36, 'Lisbon', 'Лиссабон', 3],
];
// geoname id, name, Russian name, admin1, country, lat, lon — no media there.
const SEARCH_ONLY = [
  [470546, 'Vyborg', 'Выборг', 'Leningrad Oblast', 'RU', 60.70763, 28.75283],
  [611717, 'Telavi', 'Телави', 'Kakheti', 'GE', 41.91978, 45.47315],
  [2268339, 'Faro', 'Фару', 'Faro', 'PT', 37.01869, -7.92716],
];
const COUNTRIES = [
  [1, 'Russia', 'Россия', 'RU', 55.75, 37.62],
  [2, 'Georgia', 'Грузия', 'GE', 41.72, 44.83],
  [3, 'Portugal', 'Португалия', 'PT', 38.72, -9.14],
];

function makePoints() {
  const rnd = lcg(42);
  const pts = [];
  let id = 4000;
  for (const [cid, , , , , lat, lon, spread, n] of CITIES) {
    for (let i = 0; i < n; i++) {
      pts.push({ id: id++, lat: lat + (rnd() - 0.5) * spread, lon: lon + (rnd() - 0.5) * spread * 1.6, place: cid, rating: Math.floor(rnd() * 6), flagged: rnd() < 0.2 });
    }
  }
  return pts;
}
const POINTS = makePoints();

function initialState() {
  const faces = {};
  const add = (f) => {
    faces[f.id] = { source: 'detector', quality: 0.9, score: null, person_id: null, person_name: null, ...f };
  };
  add({ id: 311, media_id: 1201, box: EXAMPLE_FACE_BOX, state: 'confirmed', person_id: 5 });
  add({ id: 312, media_id: 1201, box: { x: 0.12, y: 0.3, w: 0.1, h: 0.14 }, state: 'suggested', person_id: 6, score: 0.81 });
  add({ id: 313, media_id: 1201, box: { x: 0.7, y: 0.25, w: 0.09, h: 0.12 }, state: 'detected', cluster: 19 });
  // Confirmed faces of people 5 and 6 on media 3000…
  let fid = 400;
  for (let i = 0; i < 9; i++) add({ id: fid++, media_id: 3000 + i, box: { x: 0.3, y: 0.2, w: 0.2, h: 0.25 }, state: 'confirmed', person_id: i < 6 ? 5 : 6 });
  // Suggestions.
  for (let i = 0; i < 6; i++) add({ id: 320 + i, media_id: 3100 + i, box: { x: 0.4, y: 0.2, w: 0.2, h: 0.25 }, state: 'suggested', person_id: i < 4 ? 5 : 6, score: 0.9 - i * 0.04 });
  // Cluster members.
  for (const [cluster, n, base] of [[19, 12, 330], [20, 6, 350], [21, 3, 360]]) {
    for (let i = 0; i < n; i++) add({ id: base + i, media_id: 3200 + base + i, box: { x: 0.35, y: 0.25, w: 0.18, h: 0.22 }, state: 'detected', cluster });
  }
  return {
    nextPerson: 100,
    nextFace: 1000,
    people: {
      5: { id: 5, name: 'Мария', hidden: false, cover_face_id: 311, created_at: '2024-02-07T09:30:00Z', links: [{ source: 'album', external_id: 'B84E1E5C-3E0A-4F1B-9D7E-2C1A3B4D5E6F/L0/040', device_id: 3, label: 'Маша' }, { source: 'contact', external_id: '410FE041-5C4E-48DA-B4DE-04C15EA3DBAC', device_id: 3, label: 'Мария Иванова' }] },
      6: { id: 6, name: 'Иван', hidden: false, cover_face_id: null, created_at: '2024-03-01T10:00:00Z', links: [] },
      7: { id: 7, name: 'Anna', hidden: false, cover_face_id: null, created_at: '2024-03-02T10:00:00Z', links: [] },
      8: { id: 8, name: 'Пётр', hidden: true, cover_face_id: null, created_at: '2024-03-03T10:00:00Z', links: [] },
    },
    clusterSize: { 19: 57, 20: 12, 21: 3 },
    faces,
    media: {}, // id → overrides { edits, edits_rev, location, taken_at, developer, files }
    log: [],
  };
}

let state = null;
function load() {
  if (state) return state;
  try {
    state = JSON.parse(sessionStorage.getItem(KEY) ?? 'null');
  } catch {
    state = null;
  }
  if (!state || typeof state !== 'object' || !state.people) state = initialState();
  return state;
}
function save() {
  try {
    sessionStorage.setItem(KEY, JSON.stringify(state));
  } catch {
    // ignore
  }
}

/** Forgets the 8d mock state (called when a mock scenario is (re)started). */
/** Photos of the people fixtures (from the initial faces: deleting a face does not
 * make its photo disappear). */
let peopleMedia = null;

/** Whether `id` is a media fixture of this package (the API example 1201, the editor's
 * 2001–2009, the people photos 3000+, the map's located 4000+, edited items). */
export function knowsMedia(id) {
  const n = Number(id);
  peopleMedia ??= new Set(Object.values(initialState().faces).map((f) => f.media_id));
  return n === 1201 || (n >= 2001 && n <= 2009) || POINTS.some((p) => p.id === n)
    || peopleMedia.has(n) || n in load().media;
}

export function reset() {
  state = initialState();
  save();
}

function json(status, body) {
  return new Response(body === null ? null : JSON.stringify(body), { status, headers: body === null ? {} : { 'Content-Type': 'application/json' } });
}
function error(status, code, message, details) {
  return json(status, { error: { code, message, ...(details ? { details } : {}) } });
}

// ---------------------------------------------------------------- media
const ORIENTED_IDS = { min: 2001, max: 2008 };

function personName(id) {
  return load().people[id]?.name ?? null;
}

function faceOut(f) {
  const rest = { ...f };
  delete rest.cluster;
  delete rest.dismissed;
  return { ...rest, person_name: f.person_id ? personName(f.person_id) : null };
}

function baseDetail(id) {
  const located = POINTS.find((p) => p.id === id);
  const orientation = id >= ORIENTED_IDS.min && id <= ORIENTED_IDS.max ? id - 2000 : 1;
  const swapped = orientation >= 5;
  const d = {
    id, kind: 'photo', format: 'jpeg',
    taken_at: { utc: '2024-05-17T09:30:00Z', offset_min: 180, local: '2024-05-17T12:30:00' },
    width: swapped ? 4000 : 6000, height: swapped ? 6000 : 4000,
    rating: 3, flagged: false, hidden: false, trashed_at: null, offline: false,
    title: null, event_id: 77, duration_ms: null, edits_rev: 0, live: false,
    file_name: `IMG_${id}.JPG`, size: 4811002, orientation, comment: null,
    imported_at: '2024-05-17T10:30:00Z', file_mtime: '2024-05-17T09:31:00Z', import_roll_id: 5,
    exif: { camera_make: 'Canon', camera_model: 'EOS 6D', lens: null, iso: 100, aperture: 5.6, shutter_s: 0.004, focal_mm: 35.0 },
    location: located ? { lat: located.lat, lon: located.lon, alt: null } : null,
    place: located ? { id: located.place, name: CITIES.find((c) => c[0] === located.place)[1], country: 'RU' } : null,
    event: { id: 77, name: 'Белые ночи' },
    tags: [],
    faces: [],
    files: [{ id: null, role: 'master', file_name: `IMG_${id}.JPG`, rel_path: `2024/05/17/IMG_${id}.JPG`, size: 4811002, format: 'jpeg', width: 6000, height: 4000, sha256: null, current: true }],
    edits: null,
    developer: null,
  };
  if (id === 2009) {
    d.edits = { version: 1, basis: { width: 6000, height: 4000 }, straighten_deg: 3, crop: { left: 400, top: 300, right: 5599, bottom: 3999 }, redeye: [{ x: 3000, y: 3300, radius: 60 }], orientation: 6 };
    d.edits_rev = 1;
    d.width = 3700;
    d.height = 5200;
  }
  return d;
}

async function mediaDetail(id, example) {
  const st = load();
  let d;
  if (id === 1201) {
    d = await example('get_media_id');
    if (!d) return null;
    d.format = 'raw'; // the example's master is a NEF (files[0])
  } else {
    d = baseDetail(id);
  }
  const o = st.media[id];
  if (o) Object.assign(d, o);
  d.faces = Object.values(st.faces).filter((f) => f.media_id === id && f.state !== 'rejected').map(faceOut);
  return d;
}

function summary(d) {
  const keys = ['id', 'kind', 'format', 'taken_at', 'width', 'height', 'rating', 'flagged', 'hidden', 'trashed_at', 'offline', 'title', 'event_id', 'duration_ms', 'edits_rev', 'live'];
  return Object.fromEntries(keys.map((k) => [k, d[k] ?? null]));
}

function overrides(id) {
  const st = load();
  st.media[id] = st.media[id] ?? {};
  return st.media[id];
}

function parseBbox(s) {
  if (!s) return null;
  const v = String(s).split(',').map(Number);
  if (v.length !== 4 || v.some((x) => !Number.isFinite(x))) return null;
  return { minLon: v[0], minLat: v[1], maxLon: v[2], maxLat: v[3] };
}

function filteredPoints(q) {
  const box = parseBbox(q.get('bbox'));
  const place = q.get('place') ? Number(q.get('place')) : null;
  const rmin = q.get('rating_min') ? Number(q.get('rating_min')) : null;
  const flagged = q.get('flagged');
  const person = q.get('person') ? Number(q.get('person')) : null;
  return POINTS.filter((p) => {
    const ov = load().media[p.id];
    const loc = ov && 'location' in ov ? ov.location : p;
    if (!loc) return false;
    if (box && !(loc.lon >= box.minLon && loc.lon <= box.maxLon && loc.lat >= box.minLat && loc.lat <= box.maxLat)) return false;
    if (place !== null) {
      const city = CITIES.find((c) => c[0] === p.place);
      if (!(p.place === place || city[3] === place || city[4] === place)) return false;
    }
    if (rmin !== null && p.rating < rmin) return false;
    if (flagged === 'true' && !p.flagged) return false;
    if (person !== null && p.id % 7 !== person % 7) return false;
    return true;
  }).map((p) => {
    const ov = load().media[p.id];
    return ov && 'location' in ov ? { ...p, lat: ov.location.lat, lon: ov.location.lon } : p;
  });
}

function clusters(q) {
  const zoom = Math.max(0, Math.min(22, Number(q.get('zoom') ?? 2)));
  const cell = (360 / 2 ** zoom) * (60 / 256);
  const groups = new Map();
  for (const p of filteredPoints(q)) {
    const key = `${Math.floor(p.lon / cell)}:${Math.floor(p.lat / cell)}`;
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(p);
  }
  const out = [];
  for (const pts of groups.values()) {
    const lat = pts.reduce((a, p) => a + p.lat, 0) / pts.length;
    const lon = pts.reduce((a, p) => a + p.lon, 0) / pts.length;
    const cover = pts.reduce((best, p) => (p.rating > best.rating ? p : best), pts[0]);
    const minLon = Math.min(...pts.map((p) => p.lon));
    const maxLon = Math.max(...pts.map((p) => p.lon));
    const minLat = Math.min(...pts.map((p) => p.lat));
    const maxLat = Math.max(...pts.map((p) => p.lat));
    const r = (v) => Math.round(v * 1e4) / 1e4;
    out.push({ lat, lon, count: pts.length, cover: cover.id, bbox: `${r(minLon)},${r(minLat)},${r(maxLon)},${r(maxLat)}` });
  }
  return out;
}

/**
 * The server's rules for an edit document (gallery-types Edits::validate), written out
 * independently of the client's model.js so mock mode catches invalid documents.
 */
function serverValidation(e) {
  if (!e || e.version !== 1) return 'unsupported version';
  const known = ['version', 'basis', 'redeye', 'straighten_deg', 'crop', 'orientation', 'adjustments'];
  for (const k of Object.keys(e)) if (!known.includes(k)) return `unknown field ${k}`;
  const uint = (v) => Number.isInteger(v) && v >= 0;
  if ((e.redeye?.length || e.crop) && !e.basis) return 'redeye/crop require basis dimensions';
  const a = e.straighten_deg ?? 0;
  if (!Number.isFinite(a) || Math.abs(a) > 45) return `straighten angle ${a} is out of range`;
  if (e.crop) {
    const c = e.crop;
    if (![c.left, c.top, c.right, c.bottom].every(uint)) return 'crop: not unsigned integers';
    const r = Math.abs((a * Math.PI) / 180);
    const W = e.basis.width;
    const H = e.basis.height;
    const sw = a ? Math.round(W * Math.cos(r) + H * Math.sin(r)) : W;
    const sh = a ? Math.round(H * Math.cos(r) + W * Math.sin(r)) : H;
    if (c.left > c.right || c.top > c.bottom || c.right >= sw || c.bottom >= sh) return `crop ${JSON.stringify(c)} is empty or outside the basis`;
  }
  for (const r of e.redeye ?? []) {
    if (!Number.isInteger(r.x) || !Number.isInteger(r.y) || !uint(r.radius) || r.radius === 0 || r.x < 0 || r.y < 0 || r.x >= e.basis.width || r.y >= e.basis.height) return `redeye ${JSON.stringify(r)} is outside the basis`;
  }
  if (e.orientation !== undefined && e.orientation !== null && !(Number.isInteger(e.orientation) && e.orientation >= 1 && e.orientation <= 8)) return 'orientation';
  if (e.adjustments) {
    const ranges = { exposure: [-16, 16], contrast: [-16, 16], saturation: [-16, 16], tint: [-16, 16], temperature: [-16, 16], shadows: [0, 32], highlights: [-32, 0] };
    for (const [k, [lo, hi]] of Object.entries(ranges)) {
      const v = e.adjustments[k] ?? 0;
      if (!Number.isFinite(v) || v < lo || v > hi) return `adjustment ${k} = ${v} is out of range`;
    }
    const x = e.adjustments.expansion ?? { black: 0, white: 255 };
    if (!(uint(x.black) && uint(x.white) && x.white <= 255 && x.black < x.white)) return 'adjustment expansion';
  }
  return null;
}

// ---------------------------------------------------------------- places
function placeInfo(id) {
  const c = CITIES.find((x) => x[0] === id);
  if (c) {
    const a = ADMIN1.find((x) => x[0] === c[3]);
    const co = COUNTRIES.find((x) => x[0] === c[4]);
    return { id, geoname_id: 498800 + id, name: c[1], admin1: a[1], country: co[3], lat: c[5], lon: c[6], media_count: c[8], level: 'city', parent: c[3], names: { ru: c[2] } };
  }
  const a = ADMIN1.find((x) => x[0] === id);
  if (a) {
    const cities = CITIES.filter((x) => x[3] === id);
    const co = COUNTRIES.find((x) => x[0] === a[3]);
    return { id, geoname_id: 500000 + id, name: a[1], admin1: a[1], country: co[3], lat: cities[0][5], lon: cities[0][6], media_count: cities.reduce((s, x) => s + x[8], 0), level: 'admin1', parent: a[3], names: { ru: a[2] } };
  }
  const co = COUNTRIES.find((x) => x[0] === id);
  if (co) {
    const cities = CITIES.filter((x) => x[4] === id);
    return { id, geoname_id: 600000 + id, name: co[1], admin1: null, country: co[3], lat: co[4], lon: co[5], media_count: cities.reduce((s, x) => s + x[8], 0), level: 'country', parent: null, names: { ru: co[2] } };
  }
  return null;
}

function places(q) {
  const all = [...COUNTRIES.map((c) => c[0]), ...ADMIN1.map((a) => a[0]), ...CITIES.map((c) => c[0])].map(placeInfo);
  let items = all;
  const level = q.get('level');
  const parent = q.get('parent');
  const text = (q.get('q') ?? '').toLowerCase();
  if (level) items = items.filter((p) => p.level === level);
  if (parent) items = items.filter((p) => p.parent === Number(parent));
  if (text) items = items.filter((p) => p.name.toLowerCase().includes(text) || Object.values(p.names).some((n) => n.toLowerCase().includes(text)));
  items.sort((a, b) => b.media_count - a.media_count);
  return { items, next: null };
}

// ---------------------------------------------------------------- people
function personSummary(p) {
  const st = load();
  const faces = Object.values(st.faces);
  const own = faces.filter((f) => f.person_id === p.id && (f.state === 'confirmed' || f.state === 'manual'));
  const sugg = faces.filter((f) => f.person_id === p.id && f.state === 'suggested');
  const base = p.id === 5 ? 406 : 0; // the example's large counts, plus what the mock holds
  return { id: p.id, name: p.name, hidden: p.hidden, cover_face_id: p.cover_face_id ?? own[0]?.id ?? null, face_count: base + own.length, suggestion_count: sugg.length };
}

function personDetail(p) {
  return { ...personSummary(p), links: p.links ?? [], created_at: p.created_at };
}

function clusterList() {
  const st = load();
  const by = new Map();
  for (const f of Object.values(st.faces)) {
    if (f.state !== 'detected' || !f.cluster) continue;
    if (!by.has(f.cluster)) by.set(f.cluster, []);
    by.get(f.cluster).push(f);
  }
  return Array.from(by.entries())
    .map(([id, fs]) => ({ id, size: Math.max(st.clusterSize[id] ?? fs.length, fs.length), sample: fs.slice(0, 12).map(faceOut) }))
    .sort((a, b) => b.size - a.size);
}

function confirmFaces(ids, personId) {
  const st = load();
  for (const fid of ids) {
    const f = st.faces[fid];
    if (!f) continue;
    f.state = f.source === 'manual' ? 'manual' : 'confirmed';
    f.person_id = personId;
    delete f.cluster;
  }
}

// ---------------------------------------------------------------- dispatcher
/**
 * Handles an 8d request; returns a Response or undefined (not ours).
 * @param {{ method: string, path: string, query: URLSearchParams, body: any, example: (name) => Promise<any> }} r
 */
export async function handle({ method, path, query, body, example }) {
  const st = load();
  const key = `${method} ${path}`;
  let m;

  // ----- media
  if ((m = /^GET \/media\/(\d+)$/.exec(key))) {
    const d = await mediaDetail(Number(m[1]), example);
    return d ? json(200, d) : error(404, 'not_found', 'no such media');
  }
  if ((m = /^PATCH \/media\/(\d+)$/.exec(key))) {
    const id = Number(m[1]);
    const ov = overrides(id);
    for (const k of ['title', 'comment', 'rating', 'flagged', 'hidden', 'developer']) if (body && k in body) ov[k] = body[k];
    if (body && 'current_file' in body) {
      const d = await mediaDetail(id, example);
      const files = d?.files ?? [];
      const target = files.find((f) => (body.current_file === null ? f.role === 'master' : f.id === body.current_file));
      if (!target || !['master', 'edited', 'raw_development'].includes(target.role)) return error(422, 'validation_failed', 'current_file: not a version of this item');
      ov.files = files.map((f) => ({ ...f, current: f === target }));
      ov.edits_rev = (d.edits_rev ?? 0) + 1;
    }
    if (body && 'location' in body) {
      ov.location = body.location ? { lat: body.location.lat, lon: body.location.lon, alt: body.location.alt ?? null } : null;
      ov.place = null;
    }
    if (body?.taken_at) ov.taken_at = { utc: `${body.taken_at.local}Z`, offset_min: body.taken_at.offset_min ?? null, local: body.taken_at.local };
    st.log.push({ op: 'patch', id, body });
    save();
    return json(200, await mediaDetail(id, example));
  }
  if (key === 'POST /media/bulk' && body?.op && ['set_location', 'rotate', 'set_taken_at'].includes(body.op)) {
    for (const id of body.media ?? []) {
      const ov = overrides(id);
      if (body.op === 'set_location') ov.location = body.args?.location ? { lat: body.args.location.lat, lon: body.args.location.lon, alt: null } : null;
      if (body.op === 'set_taken_at') ov.taken_at = { utc: `${body.args.taken_at.local}Z`, offset_min: body.args.taken_at.offset_min ?? null, local: body.args.taken_at.local };
      if (body.op === 'rotate') {
        const d = await mediaDetail(id, example);
        const o = d?.edits?.orientation ?? d?.orientation ?? 1;
        const next = body.args?.direction === 'ccw' ? { 1: 8, 8: 3, 3: 6, 6: 1, 2: 5, 5: 4, 4: 7, 7: 2 }[o] : { 1: 6, 6: 3, 3: 8, 8: 1, 2: 7, 7: 4, 4: 5, 5: 2 }[o];
        ov.edits = { ...(d?.edits ?? { version: 1 }), orientation: next };
        ov.edits_rev = (d?.edits_rev ?? 0) + 1;
      }
    }
    st.log.push({ op: `bulk:${body.op}`, ids: body.media, args: body.args ?? null });
    save();
    return json(200, { affected: (body.media ?? []).length });
  }
  if ((m = /^PUT \/media\/(\d+)\/edits$/.exec(key))) {
    const id = Number(m[1]);
    const d = await mediaDetail(id, example);
    if (!d) return error(404, 'not_found', 'no such media');
    const rev = d.edits_rev ?? 0;
    if (body?.expected_rev !== undefined && body.expected_rev !== null && body.expected_rev !== rev) {
      return error(412, 'edit_conflict', `edit revision is ${rev}, not ${body.expected_rev}`, { edits_rev: rev });
    }
    const e = body?.edits;
    const bad = serverValidation(e);
    if (bad) return error(422, 'validation_failed', `edits: ${bad}`);
    const ov = overrides(id);
    const empty = !e.redeye?.length && !e.straighten_deg && !e.crop && !e.orientation && !e.adjustments;
    ov.edits = empty ? null : e;
    ov.edits_rev = rev + 1;
    st.log.push({ op: 'put_edits', id, edits: e, expected_rev: body.expected_rev });
    save();
    return json(200, { edits: ov.edits, edits_rev: ov.edits_rev });
  }
  if ((m = /^DELETE \/media\/(\d+)\/edits$/.exec(key))) {
    const id = Number(m[1]);
    const d = await mediaDetail(id, example);
    const ov = overrides(id);
    ov.edits = null;
    ov.edits_rev = (d?.edits_rev ?? 0) + 1;
    save();
    return json(200, { edits: null, edits_rev: ov.edits_rev });
  }
  if ((m = /^POST \/media\/(\d+)\/edits\/enhance$/.exec(key))) {
    return json(200, { adjustments: { exposure: 1.5, contrast: 2, saturation: 1, tint: 0, temperature: -1, shadows: 6, highlights: -4, expansion: { black: 4, white: 251 } } });
  }
  if ((m = /^POST \/media\/(\d+)\/versions$/.exec(key))) {
    const id = Number(m[1]);
    const name = query.get('file_name') ?? 'edited.jpg';
    // Added beside the other files; PATCH current_file shows it.
    const f = { id: 900 + id, role: 'edited', file_name: name, rel_path: `2024/05/17/${name}`, size: 1000, format: 'jpeg', width: 6000, height: 4000, sha256: null, current: false };
    const d = await mediaDetail(id, example);
    overrides(id).files = [...(d.files ?? []).filter((x) => x.id !== f.id), f];
    st.log.push({ op: 'version', id, name });
    save();
    return json(201, f);
  }
  if ((m = /^POST \/media\/(\d+)\/render-preview$/.exec(key))) {
    const id = Number(m[1]);
    const d = await mediaDetail(id, example);
    if (!d) return error(404, 'not_found', 'no such media');
    const bad = serverValidation(body?.edits);
    if (bad) return error(422, 'validation_failed', `edits: ${bad}`);
    st.log.push({ op: 'render_preview', id, edits: body.edits, max_edge: body.max_edge ?? null });
    save();
    // The first render of the page finds the server busy (503 + Retry-After: 1).
    renderPreviews += 1;
    if (renderPreviews === 1) {
      return new Response(JSON.stringify({ error: { code: 'derivative_unavailable', message: 'mock: renderer busy' } }), { status: 503, headers: { 'Content-Type': 'application/json', 'Retry-After': '1' } });
    }
    return new Response(await renderJpeg(d, body.edits, body.max_edge), { status: 200, headers: { 'Content-Type': 'image/jpeg', 'Cache-Control': 'no-store' } });
  }
  if ((m = /^POST \/media\/(\d+)\/faces$/.exec(key))) {
    const id = Number(m[1]);
    const fid = st.nextFace++;
    st.faces[fid] = { id: fid, media_id: id, box: body.box, state: 'manual', source: 'manual', person_id: body.person_id ?? null, quality: null, score: null };
    save();
    return json(201, faceOut(st.faces[fid]));
  }
  if (key === 'GET /media' && (query.has('person') || query.has('bbox') || query.has('place'))) {
    let ids;
    if (query.has('person')) {
      const pid = Number(query.get('person'));
      ids = [...new Set(Object.values(st.faces).filter((f) => f.person_id === pid && (f.state === 'confirmed' || f.state === 'manual')).map((f) => f.media_id))];
    } else {
      ids = filteredPoints(query).map((p) => p.id);
    }
    if (query.has('cursor')) return json(200, { items: [], next: null });
    const limit = Math.min(500, Number(query.get('limit') ?? 100));
    const items = [];
    for (const id of ids.slice(0, limit)) items.push(summary(await mediaDetail(id, example)));
    return json(200, { items, next: null });
  }
  if (key === 'GET /media/buckets' && (query.has('person') || query.has('bbox') || query.has('place'))) {
    let n;
    if (query.has('person')) {
      const pid = Number(query.get('person'));
      n = new Set(Object.values(st.faces).filter((f) => f.person_id === pid && (f.state === 'confirmed' || f.state === 'manual')).map((f) => f.media_id)).size;
    } else {
      n = filteredPoints(query).length;
    }
    const by = query.get('by') ?? 'month';
    return json(200, { by, buckets: n ? [{ key: by === 'day' ? '2024-05-17' : '2024-05', count: Math.min(n, 500) }] : [] });
  }

  // ----- people
  if (key === 'GET /people') {
    const hidden = query.get('hidden') === 'true';
    const q = (query.get('q') ?? '').toLowerCase();
    if (query.has('cursor')) return json(200, { items: [], next: null });
    const items = Object.values(st.people)
      .filter((p) => (hidden || !p.hidden) && (!q || p.name.toLowerCase().includes(q)))
      .map(personSummary)
      .sort((a, b) => b.face_count - a.face_count || a.name.localeCompare(b.name));
    return json(200, { items, next: null });
  }
  if (key === 'POST /people') {
    if (!body?.name?.trim()) return error(422, 'validation_failed', 'name: must not be empty');
    const id = st.nextPerson++;
    st.people[id] = { id, name: body.name.trim(), hidden: false, cover_face_id: null, created_at: new Date().toISOString().replace(/\.\d+Z$/, 'Z'), links: [] };
    const faces = [...(body.faces ?? [])];
    if (body.cluster_id) for (const f of Object.values(st.faces)) if (f.cluster === body.cluster_id && f.state === 'detected') faces.push(f.id);
    confirmFaces(faces, id);
    if (body.cluster_id) delete st.clusterSize[body.cluster_id];
    save();
    return json(201, personDetail(st.people[id]));
  }
  if (key === 'POST /people/merge') {
    const into = st.people[body?.into];
    if (!into) return error(404, 'not_found', 'person not found');
    for (const pid of body.people ?? []) {
      if (pid === into.id || !st.people[pid]) continue;
      for (const f of Object.values(st.faces)) if (f.person_id === pid) f.person_id = into.id;
      into.links = [...(into.links ?? []), ...(st.people[pid].links ?? [])];
      delete st.people[pid];
    }
    save();
    return json(200, personDetail(into));
  }
  if ((m = /^(GET|PATCH|DELETE) \/people\/(\d+)$/.exec(key))) {
    const p = st.people[Number(m[2])];
    if (!p) return error(404, 'not_found', 'person not found');
    if (m[1] === 'GET') return json(200, personDetail(p));
    if (m[1] === 'DELETE') {
      for (const f of Object.values(st.faces)) if (f.person_id === p.id) {
        f.person_id = null;
        f.state = 'detected';
      }
      delete st.people[p.id];
      save();
      return json(204, null);
    }
    if (body && 'name' in body && body.name !== null) {
      if (!String(body.name).trim()) return error(422, 'validation_failed', 'name: must not be empty');
      p.name = String(body.name).trim();
    }
    if (body && 'hidden' in body && body.hidden !== null) p.hidden = !!body.hidden;
    if (body && 'cover_face_id' in body) p.cover_face_id = body.cover_face_id;
    save();
    return json(200, personDetail(p));
  }
  if ((m = /^POST \/people\/(\d+)\/links$/.exec(key))) {
    const p = st.people[Number(m[1])];
    if (!p) return error(404, 'not_found', 'person not found');
    p.links = [...(p.links ?? []), body];
    save();
    return json(200, personDetail(p));
  }
  if ((m = /^DELETE \/people\/(\d+)\/links$/.exec(key))) {
    const p = st.people[Number(m[1])];
    if (!p) return error(404, 'not_found', 'person not found');
    const dev = query.get('device_id');
    const before = (p.links ?? []).length;
    p.links = (p.links ?? []).filter((l) => !(l.source === query.get('source') && l.external_id === query.get('external_id') && String(l.device_id ?? '') === (dev ?? '')));
    if (p.links.length === before) return error(404, 'not_found', 'no such link');
    st.log.push({ op: 'unlink', id: p.id, query: query.toString() });
    save();
    return json(200, personDetail(p));
  }

  // ----- faces
  if ((m = /^GET \/people\/(\d+)\/faces$/.exec(key))) {
    const pid = Number(m[1]);
    if (!st.people[pid]) return error(404, 'not_found', 'person not found');
    const wanted = query.get('state');
    if (wanted && !['confirmed', 'manual', 'suggested'].includes(wanted)) return error(422, 'validation_failed', 'state: confirmed, manual or suggested');
    if (query.has('cursor')) return json(200, { items: [], next: null });
    const states = wanted ? [wanted] : ['confirmed', 'manual', 'suggested'];
    const items = Object.values(st.faces).filter((f) => f.person_id === pid && states.includes(f.state)).sort((a, b) => b.media_id - a.media_id).map(faceOut);
    st.log.push({ op: 'person_faces', id: pid, state: wanted ?? null });
    save();
    return json(200, { items, next: null });
  }
  if ((m = /^GET \/faces\/clusters\/(\d+)\/faces$/.exec(key))) {
    const cid = Number(m[1]);
    const items = Object.values(st.faces).filter((f) => f.state === 'detected' && f.cluster === cid).sort((a, b) => (b.quality ?? 0) - (a.quality ?? 0)).map(faceOut);
    if (!items.length) return error(404, 'not_found', 'no such cluster');
    if (query.has('cursor')) return json(200, { items: [], next: null });
    return json(200, { items, next: null });
  }
  if ((m = /^POST \/faces\/clusters\/(\d+)\/(assign|dismiss|restore)$/.exec(key))) {
    const cid = Number(m[1]);
    st.dismissed = st.dismissed ?? {};
    const members = Object.values(st.faces).filter((f) => f.state === 'detected' && f.cluster === cid);
    st.log.push({ op: `cluster:${m[2]}`, id: cid, body: body ?? null });
    if (m[2] === 'assign') {
      const person = st.people[body?.person_id];
      if (!person) return error(422, 'validation_failed', 'person_id: no such person');
      if (!members.length) return error(404, 'not_found', 'no such cluster');
      confirmFaces(members.map((f) => f.id), person.id);
      delete st.clusterSize[cid];
      save();
      return json(200, { person: personSummary(person), assigned: members.length, skipped_rejected: 0 });
    }
    if (m[2] === 'dismiss') {
      if (!members.length) return error(404, 'not_found', 'no such cluster');
      for (const f of members) {
        delete f.cluster;
        f.dismissed = cid;
      }
      st.dismissed[cid] = st.clusterSize[cid] ?? members.length;
      delete st.clusterSize[cid];
      save();
      return json(200, { cluster_id: cid, faces: members.length });
    }
    if (!(cid in st.dismissed)) return error(404, 'not_found', 'nothing dismissed under this label');
    let n = 0;
    for (const f of Object.values(st.faces)) {
      if (f.dismissed !== cid) continue;
      delete f.dismissed;
      if (f.state !== 'detected') continue;
      f.cluster = cid;
      n += 1;
    }
    st.clusterSize[cid] = st.dismissed[cid];
    delete st.dismissed[cid];
    save();
    return json(200, { cluster_id: cid, faces: n });
  }
  if (key === 'GET /faces/clusters') {
    if (query.has('cursor')) return json(200, { items: [], next: null });
    return json(200, { items: clusterList(), next: null });
  }
  if (key === 'GET /faces/suggestions') {
    if (query.has('cursor')) return json(200, { items: [], next: null });
    const pid = query.get('person') ? Number(query.get('person')) : null;
    const items = Object.values(st.faces).filter((f) => f.state === 'suggested' && (pid === null || f.person_id === pid)).sort((a, b) => (b.score ?? 0) - (a.score ?? 0)).map(faceOut);
    return json(200, { items, next: null });
  }
  if ((m = /^POST \/faces\/(\d+)\/(confirm|reject|assign)$/.exec(key))) {
    const f = st.faces[Number(m[1])];
    if (!f) return error(404, 'not_found', 'face not found');
    if (m[2] === 'reject') {
      f.state = 'rejected';
      f.person_id = null;
      delete f.cluster;
    } else {
      const pid = m[2] === 'assign' ? body?.person_id : body?.person_id ?? f.person_id;
      if (!pid || !st.people[pid]) return error(422, 'validation_failed', 'person_id: no such person');
      confirmFaces([f.id], pid);
    }
    st.log.push({ op: `face:${m[2]}`, id: f.id, body: body ?? null });
    save();
    return json(200, faceOut(f));
  }
  if ((m = /^DELETE \/faces\/(\d+)$/.exec(key))) {
    if (!st.faces[Number(m[1])]) return error(404, 'not_found', 'face not found');
    delete st.faces[Number(m[1])];
    save();
    return json(204, null);
  }

  // ----- map and places
  if (key === 'GET /map/clusters') {
    if (!query.has('zoom')) return error(400, 'bad_request', 'zoom: missing');
    st.log.push({ op: 'clusters', query: query.toString() });
    if (st.log.length > 200) st.log.splice(0, st.log.length - 200);
    save();
    return json(200, clusters(query));
  }
  if (key === 'GET /places/search') {
    const q = (query.get('q') ?? '').trim().toLowerCase();
    if (!q) return error(422, 'validation_failed', 'q: must not be empty');
    const limit = Math.max(1, Math.min(50, Number(query.get('limit') ?? 20) || 20));
    const all = [
      ...CITIES.map(([id, name, ru, a1, cid, lat, lon]) => ({ geoname_id: 498800 + id, name, name_ru: ru, admin1: ADMIN1.find((a) => a[0] === a1)?.[1] ?? null, country: COUNTRIES.find((c) => c[0] === cid)?.[3] ?? null, lat, lon, place_id: id })),
      // Localities without media (only the geocoder knows them).
      ...SEARCH_ONLY.map(([gid, name, ru, admin1, country, lat, lon]) => ({ geoname_id: gid, name, name_ru: ru, admin1, country, lat, lon, place_id: null })),
    ];
    const items = all.filter((x) => x.name.toLowerCase().includes(q) || (x.name_ru ?? '').toLowerCase().includes(q)).slice(0, limit);
    st.log.push({ op: 'places_search', q: query.get('q') });
    save();
    return json(200, { items });
  }
  if (key === 'GET /places') return json(200, places(query));
  if ((m = /^GET \/places\/(\d+)$/.exec(key))) {
    const p = placeInfo(Number(m[1]));
    return p ? json(200, p) : error(404, 'not_found', 'place not found');
  }
  return undefined;
}

let renderPreviews = 0;

/** A JPEG with the display proportions of `edits` applied to item `d` (render-preview stand-in). */
async function renderJpeg(d, edits, maxEdge) {
  const o = d.orientation ?? 1;
  const [bw, bh] = swapsDimensions(o) ? [d.height, d.width] : [d.width, d.height];
  const doc = fromEdits(edits, o, edits?.basis ?? { width: bw || 1, height: bh || 1 });
  const [w, h] = pipeline(doc).display;
  const k = Math.min(1, (maxEdge || 2048) / Math.max(w, h));
  const cw = Math.max(1, Math.round(w * k));
  const ch = Math.max(1, Math.round(h * k));
  const c = new OffscreenCanvas(cw, ch);
  const g = c.getContext('2d');
  const grad = g.createLinearGradient(0, 0, cw, ch);
  grad.addColorStop(0, '#3a6ea5');
  grad.addColorStop(1, '#e0a040');
  g.fillStyle = grad;
  g.fillRect(0, 0, cw, ch);
  return c.convertToBlob({ type: 'image/jpeg', quality: 0.8 });
}

/** URL rewrites for images (mock.js asks first); null = not ours. */
export function rewrite(url) {
  let m;
  if (/\/map\/tiles\//.test(url)) return '/mock/tile.svg';
  if (/\/faces\/\d+\/crop/.test(url)) return '/mock/face.svg';
  if ((m = /\/media\/(\d+)\/(preview|original|thumb\/\d+)/.exec(url))) {
    const id = Number(m[1]);
    // The browser applies the EXIF orientation to an original, the server to a preview.
    if (id >= ORIENTED_IDS.min && id <= ORIENTED_IDS.max) return `/mock/photo-o${id - 2000}.svg`;
    // 2009's master has orientation 1: its original and unedited preview are o1.
    if (id === 2009 && (m[2] === 'original' || /[?&]edits=none/.test(url))) return '/mock/photo-o1.svg';
  }
  return null;
}

/** The request log of the 8d mock (tests inspect it). */
export function log() {
  return load().log;
}
