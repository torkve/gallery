// Mock of the resumable upload protocol (docs/PROTOCOL.md §6) for mock mode.
//
// A small state machine behind POST /uploads/check, POST /uploads (Upload-Token),
// HEAD/PATCH /uploads/{id} (Upload-Offset), POST /uploads/{id}/finish and
// DELETE /uploads/{id} (discard), with the
// protocol's checks: token per upload, offset must match, Content-Type
// application/offset+octet-stream, body may not pass the declared size, SHA-256
// verified when the last byte arrives (crypto.subtle over the received chunks).
//
// Seeded content (the smoke tests build files with exactly these bytes):
//   "mock: already in the library\n" → known, media 1201
//   "mock: removed by a user\n"      → known + ignored (POST /uploads → 409 content_ignored)
// File-name triggers (to exercise the client's recovery paths):
//   *flaky*        the first PATCH stores half of its body, then the connection "breaks"
//   *slow*         every PATCH takes 400 ms (pause/resume can be tested)
//   *unsupported*  finish answers 422 unsupported_format (the upload is discarded)
//   *retry*        the first finish answers 503 (the client retries finish)
//   *lostfinish*   the first finish imports but its answer is lost (network error);
//                  HEAD then answers 401 (finished), so the client must repeat finish
// Upload state (not the bytes) survives a reload in sessionStorage, like the server's
// staging area survives a client restart.

const STATE_KEY = 'gallery.mockUploads';
const KNOWN = new Map([['7f70e5186472f81719873a82f31f9f99f79cbae10a84f6e65d17df87a4092e3a', 1201]]);
const IGNORED = new Set(['25569b5decdb91e69d11a221842203b1590870d47208acd043e881e7170b1113']);

let state = null;
const bytes = new Map(); // upload id → Blob[] received in this page

function load() {
  if (state) return state;
  try {
    state = JSON.parse(sessionStorage.getItem(STATE_KEY) ?? 'null');
  } catch {
    state = null;
  }
  if (!state || typeof state !== 'object') state = { nextId: 901, nextMedia: 5001, uploads: {}, known: {}, log: [] };
  return state;
}

function save() {
  try {
    sessionStorage.setItem(STATE_KEY, JSON.stringify(state));
  } catch {
    // ignore
  }
}

function token() {
  const b = crypto.getRandomValues(new Uint8Array(24));
  return btoa(String.fromCharCode(...b)).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

function headerOf(init, name) {
  const h = init.headers ?? {};
  if (h instanceof Headers) return h.get(name);
  const k = Object.keys(h).find((x) => x.toLowerCase() === name.toLowerCase());
  return k ? String(h[k]) : null;
}

async function sha256Hex(blobs) {
  const buf = await new Blob(blobs).arrayBuffer();
  const d = new Uint8Array(await crypto.subtle.digest('SHA-256', buf));
  return Array.from(d, (b) => b.toString(16).padStart(2, '0')).join('');
}

function knownMedia(sha) {
  if (KNOWN.has(sha)) return KNOWN.get(sha);
  return load().known[sha] ?? null;
}

/** The mutating upload requests seen (tests read it). */
/** Whether `id` is an item an upload of this mock created. */
export function knowsMedia(id) {
  return Object.values(load().known).includes(Number(id));
}

export function uploadLog() {
  return load().log.slice();
}

/** Forgets all mock upload state (tests). */
export function resetUploads() {
  state = { nextId: 901, nextMedia: 5001, uploads: {}, known: {}, log: [] };
  bytes.clear();
  save();
}

/**
 * Handles an /uploads request, or returns null for other paths.
 * ctx: { method, path, init, body, json, error }
 */
export async function handleUploads({ method, path, init, body, json, error }) {
  if (!path.startsWith('/uploads')) return null;
  const st = load();
  const log = (entry) => {
    st.log.push(entry);
    if (st.log.length > 500) st.log.shift();
  };

  if (method === 'POST' && path === '/uploads/check') {
    const items = Array.isArray(body?.items) ? body.items : [];
    if (items.length > 500) return error(422, 'validation_failed', 'at most 500 items');
    log({ op: 'check', n: items.length });
    save();
    return json(200, {
      items: items.map(({ sha256, size }) => {
        if (IGNORED.has(sha256)) return { sha256, size, status: 'known', ignored: true };
        const media = knownMedia(sha256);
        if (media) return { sha256, size, status: 'known', media_id: media, ignored: false };
        const up = Object.values(st.uploads).find((u) => u.sha256 === sha256 && u.size === size && !u.finished);
        if (up) return { sha256, size, status: 'partial', upload_id: up.id, offset: up.offset };
        return { sha256, size, status: 'new' };
      }),
    });
  }

  if (method === 'POST' && path === '/uploads') {
    const { sha256, size, file_name: name } = body ?? {};
    if (!/^[0-9a-f]{64}$/.test(sha256 ?? '') || !Number.isInteger(size) || size < 0 || !name) {
      return error(422, 'validation_failed', 'sha256, size and file_name are required');
    }
    if (IGNORED.has(sha256)) return error(409, 'content_ignored', 'this content was removed by a user');
    const media = knownMedia(sha256);
    if (media) return json(200, { state: 'known', media_id: media });
    let up = Object.values(st.uploads).find((u) => u.sha256 === sha256 && u.size === size && !u.finished);
    if (!up) {
      up = { id: st.nextId++, sha256, size, name, offset: 0, finished: null, flakyDone: false, retryDone: false };
      st.uploads[up.id] = up;
      bytes.set(up.id, []);
    }
    up.token = token();
    up.expires = new Date(Date.now() + 86400_000).toISOString().replace(/\.\d+Z$/, 'Z');
    log({ op: 'create', id: up.id, name, offset: up.offset });
    save();
    return json(201, { state: 'created', id: up.id, offset: up.offset, expires: up.expires }, { 'Upload-Token': up.token });
  }

  const m = /^\/uploads\/(\d+)(\/finish)?$/.exec(path);
  if (!m) return error(404, 'not_found', 'no such upload route');
  const up = st.uploads[m[1]];
  const tok = headerOf(init, 'Upload-Token');
  const authorised = up && tok && tok === up.token;

  if (method === 'HEAD' && !m[2]) {
    // After a finish the token only repeats finish (PROTOCOL.md §6.2).
    if (!authorised || up.finished) return new Response(null, { status: 401 });
    log({ op: 'head', id: up.id, offset: up.offset });
    save();
    return new Response(null, { status: 200, headers: { 'Upload-Offset': String(up.offset), 'Upload-Length': String(up.size), 'Cache-Control': 'no-store' } });
  }

  if (method === 'PATCH' && !m[2]) {
    if (!authorised) return error(401, 'upload_token_invalid', 'token missing or wrong');
    if (up.finished) return error(409, 'conflict', 'already finished');
    if (headerOf(init, 'Content-Type') !== 'application/offset+octet-stream') return error(415, 'unsupported_media_type', 'wrong Content-Type');
    const claimed = Number(headerOf(init, 'Upload-Offset'));
    if (claimed !== up.offset) {
      return error(409, 'upload_offset_mismatch', `Upload-Offset ${claimed} does not match the server offset ${up.offset}`, { offset: up.offset });
    }
    const chunk = init.body instanceof Blob ? init.body : new Blob([init.body ?? '']);
    if (up.offset + chunk.size > up.size) return error(413, 'upload_size_exceeded', 'body goes past the declared size');
    if (/slow/i.test(up.name)) await new Promise((r) => setTimeout(r, 400));
    if (init.signal?.aborted) throw new DOMException('aborted', 'AbortError');
    if (!bytes.has(up.id)) bytes.set(up.id, null); // bytes from before a reload are gone
    if (/flaky/i.test(up.name) && !up.flakyDone && chunk.size > 1) {
      // Half the body arrives and is durable, then the connection breaks.
      up.flakyDone = true;
      const half = Math.floor(chunk.size / 2);
      bytes.get(up.id)?.push(chunk.slice(0, half));
      up.offset += half;
      log({ op: 'patch-broken', id: up.id, offset: up.offset });
      save();
      throw new TypeError('NetworkError when attempting to fetch resource (mock: connection broken)');
    }
    bytes.get(up.id)?.push(chunk);
    up.offset += chunk.size;
    log({ op: 'patch', id: up.id, offset: up.offset, n: chunk.size });
    if (up.offset === up.size) {
      const got = bytes.get(up.id);
      if (got) {
        const digest = await sha256Hex(got);
        if (digest !== up.sha256) {
          delete st.uploads[up.id];
          bytes.delete(up.id);
          log({ op: 'hash-mismatch', id: up.id });
          save();
          return error(422, 'upload_hash_mismatch', 'the received bytes do not hash to the declared SHA-256');
        }
      }
    }
    save();
    return new Response(null, { status: 204, headers: { 'Upload-Offset': String(up.offset) } });
  }

  if (method === 'POST' && m[2]) {
    if (!authorised) return error(401, 'upload_token_invalid', 'token missing or wrong');
    if (up.finished) return json(200, up.finished);
    if (up.offset < up.size) return error(409, 'upload_incomplete', 'not all bytes received', { offset: up.offset });
    if (/retry/i.test(up.name) && !up.retryDone) {
      up.retryDone = true;
      save();
      return error(503, 'service_unavailable', 'mock: try again');
    }
    if (/unsupported/i.test(up.name)) {
      delete st.uploads[up.id];
      log({ op: 'finish-unsupported', id: up.id });
      save();
      return error(422, 'unsupported_format', 'not a photo or video');
    }
    const media = st.nextMedia++;
    up.finished = { state: 'imported', media_id: media };
    st.known[up.sha256] = media;
    bytes.delete(up.id);
    log({ op: 'finish', id: up.id, media_id: media, name: up.name });
    save();
    if (/lostfinish/i.test(up.name)) {
      // Imported, but the answer never reaches the client.
      throw new TypeError('NetworkError when attempting to fetch resource (mock: finish answer lost)');
    }
    return json(200, up.finished);
  }

  if (method === 'DELETE' && !m[2]) {
    if (!authorised) return error(401, 'upload_token_invalid', 'token missing or wrong');
    if (up.finished) return error(409, 'conflict', 'already imported');
    delete st.uploads[up.id];
    bytes.delete(up.id);
    log({ op: 'discard', id: up.id, name: up.name });
    save();
    return new Response(null, { status: 204 });
  }

  return error(405, 'method_not_allowed', 'mock: unsupported upload method');
}
