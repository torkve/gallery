// Mock mode: serves the docs/api-examples payloads instead of the server, so every
// view can be exercised without a backend (development and smoke tests).
//
//   /?mock=1            logged in as the example admin
//   /?mock=viewer       logged in as a viewer (role-gated UI)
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

  setTransport(async (url, init = {}) => {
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
