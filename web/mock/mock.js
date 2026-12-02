// Mock mode: serves the docs/api-examples payloads instead of the server, so every
// view can be exercised without a backend (development and smoke tests).
//
//   /?mock=1            logged in as the example admin
//   /?mock=viewer       logged in as a viewer (role-gated UI)
//   /?mock=editor       logged in as an editor
//   /?mock=anon         logged out (login page; any password works, TOTP "000000" fails)
//   /?mock=setup        first run (setup page)
//   &mock_reauth=1      recent-re-auth routes answer reauth_required until a login step succeeds
//   &mock_import=none   no Shotwell import has run (Admin → Shotwell import shows so)
//   /?mock=0            leave mock mode
//
// The scenario is remembered per tab (sessionStorage). Example payloads are fetched
// from /mock/api-examples/<method>_<path>.response.json — the debug server and
// tests/web/devserver.py serve docs/api-examples there; release builds ship no mock.
//
// Generic mapping: GET/POST/… /api/v1/a/12/b → <method>_a_id_b.response.json
// (numeric segments → "id", "-" → "_"); a missing example answers 204 for
// mutations and 404 not_found for reads. A request with ?cursor=… answers an empty
// last page so "load more" terminates. The handlers below make the auth flows and
// the stateful bits behave.

import { setTransport, setUrlRewriter } from '../js/core/api.js';
import * as mock8d from './mock-8d.js';
import * as mockLibrary from './library.js';
import * as mock8c from './mock-8c.js';
import * as mockUploads from './uploads.js';

const STATE_KEY = 'gallery.mockState';
const PREFIX = '/api/v1';
const REAUTH_ROUTES = [
  /^POST \/account\/passkeys(\/begin)?$/,
  /^DELETE \/account\/passkeys\/\d+$/,
  /^POST \/account\/totp\/(begin|confirm)$/,
  /^DELETE \/account\/totp$/,
  /^POST \/account\/recovery-codes$/,
  /^POST \/account\/devices\/pairing$/,
  /^POST \/admin\/users$/,
  /^(PATCH|DELETE) \/admin\/users\/\d+$/,
  /^POST \/media\/purge$/,
];

const cache = new Map();

// Every API call the app made, before any answer (tests: also requests the mock refuses).
const calls = [];

/** The calls since the page loaded: `{ method, path, query, body }`. */
export function callLog() {
  return calls;
}

function loadState(scenario, query) {
  let st = null;
  try {
    st = JSON.parse(sessionStorage.getItem(STATE_KEY) ?? 'null');
  } catch {
    st = null;
  }
  if (!st || st.scenario !== scenario || query.has('mock')) {
    st = {
      scenario,
      loggedIn: scenario !== 'anon' && scenario !== 'setup',
      setupRequired: scenario === 'setup',
      role: scenario === 'viewer' ? 'viewer' : scenario === 'editor' ? 'editor' : 'admin',
      reauthNeeded: query.get('mock_reauth') === '1',
      totp: true,
      // &mock_import=none: no Shotwell import has run (GET /admin/import-report → 404).
      noImport: query.get('mock_import') === 'none',
    };
  }
  return st;
}

function saveState(st) {
  try {
    sessionStorage.setItem(STATE_KEY, JSON.stringify(st));
  } catch {
    // ignore
  }
}

function json(status, body, headers = {}) {
  return new Response(body === null ? null : JSON.stringify(body), {
    status,
    headers: body === null ? headers : { 'Content-Type': 'application/json', ...headers },
  });
}

function error(status, code, message, details) {
  return json(status, { error: { code, message, ...(details ? { details } : {}) } });
}

/** Whether any mock media source has item `id`: the generated library, the 8d fixtures
 * (editor, people, map) or the upload mock's imports. */
function mediaExists(id) {
  return mockLibrary.knows(id) || mock8d.knowsMedia(id) || mockUploads.knowsMedia(id);
}

// Export tickets issued in this page: ticket → media ids (checked when redeemed).
const tickets = new Map();

/**
 * How a request of a non-administrator treats hidden media, as the server does — they
 * do not exist: `{ respond }` (404 by id, 422 where every named item must exist),
 * `{ skip: { visible, hidden } }` (a selection: hidden ids go to `skipped`),
 * `{ search }` (a query with the hidden ids left out), or `null` (nothing hidden named).
 */
function hiddenGate(method, path, query, body) {
  const hidden = (id) => mockLibrary.isHidden(id);
  const byId = /^\/media\/(\d+)(?:\/|$)/.exec(path);
  if (byId && hidden(byId[1])) return { respond: error(404, 'not_found', 'media not found') };
  if (method === 'GET' && path === '/media/tags' && query.has('ids')) {
    const ids = query.get('ids').split(',').filter(Boolean);
    if (!ids.some(hidden)) return null;
    const q = new URLSearchParams(query);
    // An item not listed (absent or hidden) is left out of the answer.
    const rest = ids.filter((id) => !hidden(id));
    if (!rest.length) return { respond: json(200, { items: [] }) };
    q.set('ids', rest.join(','));
    return { search: q.toString() };
  }
  if (method !== 'POST') return null;
  if (/^\/events\/\d+\/primary$/.test(path) && hidden(body?.media_id)) {
    return { respond: error(422, 'validation_failed', `media_id: media ${body.media_id} is not in the event`, { field: 'media_id' }) };
  }
  if (!Array.isArray(body?.media)) return null;
  const named = body.media.filter(hidden);
  if (!named.length || path === '/export/tickets') return null;
  if (path === '/events' || path === '/export') {
    return { respond: error(422, 'validation_failed', `media: no media ${named[0]}`, { field: 'media' }) };
  }
  if (/^\/events\/\d+\/split$/.test(path)) {
    return { respond: error(422, 'validation_failed', `media: media ${named[0]} is not in the event`, { field: 'media' }) };
  }
  if (/^\/media\/(bulk|trash|restore|remove|purge)$|^\/tags\/\d+\/(attach|detach)$/.test(path)) {
    return { skip: { visible: body.media.filter((id) => !hidden(id)), hidden: named.map(Number) } };
  }
  return null;
}

function randomB64url(n = 32) {
  const bytes = crypto.getRandomValues(new Uint8Array(n));
  return btoa(String.fromCharCode(...bytes)).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

/** A fake QR-looking SVG (deterministic pattern from the text). */
function fakeQr(text) {
  let seed = 0;
  for (const c of text) seed = (seed * 31 + c.charCodeAt(0)) >>> 0;
  const n = 25;
  const inFinder = (x, y) => (x < 8 && y < 8) || (x >= n - 8 && y < 8) || (x < 8 && y >= n - 8);
  let d = '';
  for (const [fx, fy] of [[0, 0], [n - 7, 0], [0, n - 7]]) {
    d += `M${fx + 2} ${fy + 2}h7v7h-7zM${fx + 3} ${fy + 3}v5h5v-5zM${fx + 4} ${fy + 4}h3v3h-3z`;
  }
  for (let y = 0; y < n; y++) {
    for (let x = 0; x < n; x++) {
      seed = (seed * 1103515245 + 12345) >>> 0;
      if (!inFinder(x, y) && (seed >>> 16) & 1) d += `M${x + 2} ${y + 2}h1v1h-1z`;
    }
  }
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${n + 4} ${n + 4}"><rect width="100%" height="100%" fill="#fff"/><path fill="#000" fill-rule="evenodd" d="${d}"/></svg>`;
}

function creationOptions(name, displayName) {
  return {
    rp: { id: location.hostname, name: 'Gallery (mock)' },
    user: { id: randomB64url(16), name, displayName },
    challenge: randomB64url(),
    pubKeyCredParams: [{ type: 'public-key', alg: -7 }, { type: 'public-key', alg: -257 }],
    timeout: 300000,
    attestation: 'none',
    authenticatorSelection: { residentKey: 'required', requireResidentKey: true, userVerification: 'required' },
    excludeCredentials: [],
  };
}

function requestOptions() {
  return { challenge: randomB64url(), timeout: 300000, rpId: location.hostname, userVerification: 'required', allowCredentials: [] };
}

function inFiveMinutes() {
  return new Date(Date.now() + 5 * 60 * 1000).toISOString().replace(/\.\d+Z$/, 'Z');
}

async function example(name) {
  if (cache.has(name)) return structuredClone(cache.get(name));
  const res = await fetch(`/mock/api-examples/${name}.response.json`);
  if (!res.ok) {
    cache.set(name, undefined);
    return undefined;
  }
  const body = await res.json();
  cache.set(name, body);
  return structuredClone(body);
}

function exampleName(method, path) {
  const segs = path.split('/').filter(Boolean);
  const out = [];
  segs.forEach((s, i) => {
    if (/^\d+$/.test(s)) {
      // Second numeric segment of /media/{id}/thumb/{size} is "size".
      out.push(i === 3 && segs[0] === 'media' && segs[2] === 'thumb' ? 'size' : 'id');
    } else {
      out.push(s.replace(/-/g, '_'));
    }
  });
  return `${method.toLowerCase()}_${out.join('_')}`;
}

function exampleUser(st) {
  return { id: 1, username: 'anna', display_name: 'Анна', role: st.role };
}

export function install(scenario, query) {
  const st = loadState(scenario, query);
  saveState(st);
  document.documentElement.dataset.mock = scenario;
  console.info(`[mock] scenario "${scenario}" — API answers come from docs/api-examples`);

  if (query.has('mock')) mock8d.reset();
  mockLibrary.setup(query);
  mock8c.setup8c(query);
  setUrlRewriter((url) => {
    const r8d = mock8d.rewrite(url);
    if (r8d) return r8d;
    // A ticket is resolved when redeemed, as on the server: an id that does not exist
    // — or is hidden, for a non-administrator — refuses it (`no media {id}`).
    const t = /\/export\/tickets\/([0-9a-f]+)/.exec(url);
    const missing = (id) => !mediaExists(id) || (st.role !== 'admin' && mockLibrary.isHidden(id));
    if (t && (tickets.get(t[1]) ?? []).some(missing)) return '/mock/export-refused';
    if (/\/(thumb|preview|original|stream|crop|download)(\/|\?|$)|\/map\/tiles\/|\/export\/tickets\/|\/media\/\d+\/files\/\d+/.test(url)) return '/mock/placeholder.svg';
    return url;
  });

  const loggedIn = () => {
    st.loggedIn = true;
    st.setupRequired = false;
    st.reauthNeeded = false;
    saveState(st);
    return json(200, { status: 'logged_in', user: exampleUser(st) });
  };

  setTransport(async function transport(url, init = {}) {
    const u = new URL(url, location.origin);
    const method = (init.method ?? 'GET').toUpperCase();
    const path = u.pathname.startsWith(PREFIX) ? u.pathname.slice(PREFIX.length) : u.pathname;
    let body = null;
    if (typeof init.body === 'string') {
      try {
        body = JSON.parse(init.body);
      } catch {
        body = null;
      }
    }
    const key = `${method} ${path}`;
    calls.push({ method, path, query: u.search, body });
    if (calls.length > 2000) calls.splice(0, calls.length - 2000);
    await new Promise((r) => setTimeout(r, 40));
    if (init.signal?.aborted) throw new DOMException('aborted', 'AbortError');

    // ----- auth state machine -----
    switch (key) {
      case 'GET /auth/state':
        return json(200, { setup_required: st.setupRequired, user: st.loggedIn ? exampleUser(st) : null, methods: ['passkey', 'password'] });
      case 'POST /auth/password/login':
        if (!body?.username || body.username === 'fail') return error(401, 'invalid_credentials', 'invalid credentials');
        return json(200, { status: 'second_factor_required', second_factor: ['totp', 'passkey', 'recovery_code'], login_ticket: 'lt_mock', expires: inFiveMinutes() });
      case 'POST /auth/totp/verify':
        if (body?.code === '000000') return error(401, 'totp_invalid', 'wrong code');
        return loggedIn();
      case 'POST /auth/passkey/login/begin':
        return json(200, { ceremony_id: 'c_mock_login', options: requestOptions() });
      case 'POST /auth/passkey/login/finish':
        return loggedIn();
      case 'POST /auth/setup/begin':
        if (!body?.setup_token) return error(401, 'invalid_setup_token', 'invalid token');
        if (body.method === 'passkey') return json(200, { ceremony_id: 'c_mock_setup', passkey: creationOptions(body.username || 'invitee', body.display_name) });
        return json(200, {
          ceremony_id: 'c_mock_setup',
          totp: { secret: 'JBSWY3DPEHPK3PXP', otpauth_uri: 'otpauth://totp/Gallery:mock?secret=JBSWY3DPEHPK3PXP&issuer=Gallery', qr_svg: fakeQr('totp') },
        });
      case 'POST /auth/setup':
        return loggedIn();
      case 'POST /auth/logout':
        st.loggedIn = false;
        saveState(st);
        return json(204, null);
      default:
        break;
    }

    if (!st.loggedIn && !path.startsWith('/health')) return error(401, 'unauthenticated', 'not logged in');
    if (st.reauthNeeded && REAUTH_ROUTES.some((re) => re.test(key))) return error(403, 'reauth_required', 'recent re-authentication required');
    if (path.startsWith('/admin') && st.role !== 'admin') return error(403, 'forbidden', 'admin only');

    // ----- stateful / adjusted answers -----
    if (key === 'GET /account') {
      const a = await example('get_account');
      a.user = exampleUser(st);
      a.totp_enabled = st.totp;
      return json(200, a);
    }
    if (key === 'POST /account/passkeys/begin') return json(200, { ceremony_id: 'c_mock_reg', options: creationOptions('anna', 'Анна') });
    if (key === 'POST /account/totp/begin') {
      return json(200, { ceremony_id: 'c_mock_totp', totp: { secret: 'JBSWY3DPEHPK3PXP', otpauth_uri: 'otpauth://totp/Gallery:anna?secret=JBSWY3DPEHPK3PXP&issuer=Gallery', qr_svg: fakeQr('totp') } });
    }
    if (key === 'POST /account/totp/confirm') {
      if (body?.code === '000000') return error(401, 'totp_invalid', 'wrong code');
      st.totp = true;
      saveState(st);
      return json(204, null);
    }
    if (key === 'DELETE /account/totp') {
      st.totp = false;
      saveState(st);
      return json(204, null);
    }
    if (key === 'POST /account/recovery-codes') {
      return json(200, { codes: Array.from({ length: 10 }, (_, i) => `MOCK-${String(i).padStart(4, '0')}-CODE`) });
    }
    if (key === 'POST /account/devices/pairing') {
      const p = await example('post_account_devices_pairing');
      p.expires = inFiveMinutes();
      p.qr_svg = fakeQr(p.code);
      return json(201, p);
    }
    if (key === 'GET /admin/import-report' && st.noImport) return error(404, 'not_found', 'no Shotwell import has run');
    const jobOp = /^POST \/admin\/jobs\/(\d+)\/(retry|cancel)$/.exec(key);
    if (jobOp) {
      const base = (await example('get_admin_jobs'))?.items?.find((j) => j.id === Number(jobOp[1]));
      if (!base) return error(404, 'not_found', 'no such job');
      st.jobs = st.jobs ?? {};
      const job = { ...base, ...(st.jobs[base.id] ?? {}) };
      const ok = jobOp[2] === 'retry' ? ['failed', 'cancelled'].includes(job.state) : job.state === 'queued';
      if (!ok) return error(409, 'conflict', `job is ${job.state}`);
      const change = jobOp[2] === 'retry' ? { state: 'queued', attempts: 0, error: null } : { state: 'cancelled' };
      st.jobs[base.id] = { ...(st.jobs[base.id] ?? {}), ...change, updated_at: new Date().toISOString().replace(/\.\d+Z$/, 'Z') };
      saveState(st);
      return json(200, { ...job, ...st.jobs[base.id] });
    }
    if (key === 'POST /admin/users') {
      const r = await example('post_admin_users');
      if (body?.username) r.user.user = { ...r.user.user, username: body.username, display_name: body.display_name, role: body.role };
      r.expires = new Date(Date.now() + 7 * 86400_000).toISOString();
      return json(201, r);
    }

    // Hidden media exist only for administrators: the `hidden` filter, PATCH {hidden} and
    // the bulk `set_hidden` are 403 for anybody else, as on the server.
    if (st.role !== 'admin') {
      const filtered = method === 'GET' && ['/media', '/media/buckets', '/media/folders', '/media/origins', '/map/clusters'].includes(path);
      if (filtered && ['true', 'only'].includes(u.searchParams.get('hidden'))) {
        return error(403, 'forbidden', 'hidden: administrators only', { field: 'hidden' });
      }
      if (method === 'PATCH' && /^\/media\/\d+$/.test(path) && body && 'hidden' in body) {
        return error(403, 'forbidden', 'hidden: administrators only', { field: 'hidden' });
      }
      if (method === 'POST' && path === '/media/bulk' && body?.op === 'set_hidden') {
        return error(403, 'forbidden', 'op: administrators only', { field: 'op' });
      }
      // A hidden item does not exist (one place for every route that names media).
      const gate = hiddenGate(method, path, u.searchParams, body);
      if (gate?.respond) return gate.respond;
      if (gate?.skip) {
        // A selection: hidden ids are skipped like ids that do not exist.
        let out = { affected: 0 };
        if (gate.skip.visible.length) {
          const r = await transport(url, { ...init, body: JSON.stringify({ ...body, media: gate.skip.visible }) });
          if (!r.ok) return r;
          out = await r.json();
        }
        const skipped = [...(out.skipped ?? []), ...gate.skip.hidden].sort((a, b) => a - b);
        return json(200, { ...out, skipped });
      }
      if (gate?.search) return transport(`${u.pathname}?${gate.search}`, init);
    }
    // Export tickets are resolved when redeemed, with the redeemer's role (the server
    // stores the request and answers 201 for hidden and absent ids alike).
    if (method === 'POST' && path === '/export/tickets') {
      const r = await mock8c.handle({ method, path, query: u.searchParams, body, init, json, error });
      if (r?.status === 201) {
        const t = await r.clone().json();
        tickets.set(t.ticket, (body?.media ?? []).map(Number));
      }
      if (r) return r;
    }

    // ----- 8b: generated library — /media, buckets, bulk, rolls, changes (library.js) -----
    const rLib = mockLibrary.handle({ method, path, query: u.searchParams, body, json, error });
    if (rLib) return rLib;

    // ----- 8c: events, tags, saved searches, duplicates, uploads (mock-8c.js) -----
    const r8c = await mock8c.handle({ method, path, query: u.searchParams, body, init, json, error });
    if (r8c) return r8c;

    // ----- 8d: editor, people/faces, map/places (mock-8d.js) -----
    const r8d = await mock8d.handle({ method, path, query: u.searchParams, body, example });
    if (r8d) return r8d;

    // ----- generic example lookup -----
    const name = exampleName(method, path);
    const data = await example(name);
    if (data === undefined) {
      if (method === 'GET') return error(404, 'not_found', `mock: no example ${name}`);
      return json(204, null);
    }
    if (u.searchParams.has('cursor') && data && typeof data === 'object' && 'items' in data) {
      return json(200, { ...data, items: [], next: null });
    }
    return json(method === 'POST' && /^post_(admin_users|events|tags|people|searches|uploads|account_passkeys|account_devices_pairing|media_id_faces|devices_pair)$/.test(name) ? 201 : 200, data);
  });
}
