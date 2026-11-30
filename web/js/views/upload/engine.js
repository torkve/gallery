// The browser upload engine (docs/PROTOCOL.md §6 with session auth).
//
//   import { uploads } from './engine.js';
//   uploads.add(files, { relPaths, options });   // File[] → queued items (one batch)
//   uploads.subscribe((snapshot) => render(snapshot));
//   uploads.pause(key) / resume(key) / cancel(key) / retry(key); pauseAll() / resumeAll()
//
// Pipeline per file: SHA-256 in a worker pool (hash-worker.js, streamed, so big
// videos never sit in memory) → POST /uploads/check (batched, ≤ 500 items) →
// POST /uploads (Upload-Token) → PATCH chunks with Upload-Offset → finish.
// Transfers run with bounded concurrency; a broken connection asks HEAD for the
// durable offset and continues; 409 upload_offset_mismatch resumes from the
// server's offset; retryable failures back off exponentially (honouring
// Retry-After). A batch's options (target event, tags) are applied once all of its
// files are settled. The engine is a module singleton: uploads continue while the
// user browses other views. In-flight state persists in IndexedDB (persist.js).

import { ApiError, api, isAbort, request } from '../../core/api.js';
import { createStore, bus } from '../../core/store.js';
import { optionsStore, setBatchOptions } from './options.js';
import * as persist from './persist.js';

const HASH_WORKERS = Math.max(1, Math.min(2, (navigator.hardwareConcurrency || 2) - 1));
const UPLOAD_CONCURRENCY = 3;
const CHECK_BATCH = 500;
const MIN_CHUNK = 1024 * 1024;
const MAX_CHUNK = 32 * 1024 * 1024;
const START_CHUNK = 4 * 1024 * 1024;
const CHUNK_TARGET_MS = 2000;
const MAX_ATTEMPTS = 6;
const BACKOFF_MAX_MS = 60_000;

/** Statuses after which nothing more happens to an item. */
export const TERMINAL = new Set(['imported', 'duplicate', 'known', 'ignored', 'failed', 'cancelled', 'skipped']);
/** Statuses that count as "done well". */
export const SUCCESS = new Set(['imported', 'duplicate', 'known']);

const VIDEO_EXT = ['mp4', 'm4v', 'mov', 'avi', 'mts', 'm2ts', 'mkv', 'webm', '3gp', '3g2', 'mpg', 'mpeg', 'wmv'];
const PHOTO_EXT = ['jpg', 'jpeg', 'jpe', 'png', 'tif', 'tiff', 'bmp', 'gif', 'webp', 'heic', 'heif', 'avif',
  'dng', 'nef', 'nrw', 'cr2', 'cr3', 'crw', 'arw', 'srf', 'sr2', 'rw2', 'orf', 'raf', 'pef', 'srw', 'x3f', 'erf', 'kdc', 'mrw', '3fr', 'rwl', 'iiq'];

/** Whether a file looks like a photo or video the server may import. */
export function isMediaFile(file) {
  const type = file.type || '';
  if (type.startsWith('image/') || type.startsWith('video/')) return true;
  const ext = (file.name.split('.').pop() || '').toLowerCase();
  return PHOTO_EXT.includes(ext) || VIDEO_EXT.includes(ext);
}

let seq = 0;
const newKey = () => `u${Date.now().toString(36)}${(++seq).toString(36)}${Math.random().toString(36).slice(2, 6)}`;

function sleep(ms, signal) {
  return new Promise((resolve, reject) => {
    const t = setTimeout(resolve, ms);
    signal?.addEventListener('abort', () => {
      clearTimeout(t);
      reject(new DOMException('aborted', 'AbortError'));
    }, { once: true });
  });
}

function retryable(e) {
  if (!(e instanceof ApiError)) return true; // unexpected client error: try again
  if (e.code === 'network' || e.code === 'rate_limited' || e.code === 'insufficient_storage' || e.code === 'quota_exceeded') return true;
  if (e.code === 'service_unavailable' || e.code === 'internal' || e.status >= 500) return true;
  return false;
}

// ----------------------------------------------------------------------------- hashing

class HashPool {
  constructor(size) {
    this.size = size;
    this.workers = [];
    this.jobs = new Map(); // id → { resolve, reject, onProgress, worker }
    this.nextId = 1;
  }

  _worker() {
    // A worker with the fewest running jobs (created lazily).
    if (this.workers.length < this.size) {
      const w = new Worker(new URL('./hash-worker.js', import.meta.url), { type: 'module' });
      w.running = 0;
      w.addEventListener('message', (e) => this._onMessage(e.data));
      w.addEventListener('error', (e) => {
        e.preventDefault?.();
        for (const [id, job] of this.jobs) {
          if (job.worker === w) {
            this.jobs.delete(id);
            w.running -= 1;
            job.reject(new Error(e.message || 'hash worker failed'));
          }
        }
      });
      this.workers.push(w);
      return w;
    }
    return this.workers.reduce((a, b) => (b.running < a.running ? b : a));
  }

  _onMessage(msg) {
    const job = this.jobs.get(msg.id);
    if (!job) return;
    if (msg.type === 'progress') {
      job.onProgress?.(msg.done);
      return;
    }
    this.jobs.delete(msg.id);
    job.worker.running -= 1;
    if (msg.type === 'done') job.resolve(msg.sha256);
    else if (msg.type === 'cancelled') job.reject(new DOMException('aborted', 'AbortError'));
    else if (msg.type === 'selftest') job.resolve(msg.results);
    else job.reject(new Error(msg.message || 'hash failed'));
  }

  hash(blob, { onProgress, signal } = {}) {
    return new Promise((resolve, reject) => {
      const id = this.nextId++;
      const worker = this._worker();
      worker.running += 1;
      this.jobs.set(id, { resolve, reject, onProgress, worker });
      signal?.addEventListener('abort', () => worker.postMessage({ type: 'cancel', id }), { once: true });
      worker.postMessage({ type: 'hash', id, blob });
    });
  }

  /** Runs the worker self-test (hex digests of `cases`). */
  selftest(cases) {
    return new Promise((resolve, reject) => {
      const id = this.nextId++;
      const worker = this._worker();
      worker.running += 1;
      this.jobs.set(id, { resolve, reject, worker });
      worker.postMessage({ type: 'selftest', id, cases });
    });
  }
}

// ----------------------------------------------------------------------------- engine

function createEngine() {
  const items = new Map(); // key → item (insertion order = display order)
  const batches = new Map(); // id → { id, options, createdAt, applied, result }
  const store = createStore({ version: 0 });
  const hashPool = new HashPool(HASH_WORKERS);
  let pausedAll = false;
  let userId = null;
  let checkTimer = null;
  let checkAttempts = 0;
  let authWait = false;
  let checkBlockedUntil = 0;
  let notifyQueued = false;
  let chunkSize = START_CHUNK;
  let lastImportAt = null;
  let restored = false;

  // --- change notification (coalesced to one per frame-ish) ---
  function notify() {
    if (notifyQueued) return;
    notifyQueued = true;
    setTimeout(() => {
      notifyQueued = false;
      store.set({ version: store.get().version + 1 });
      bus.emit('upload:progress', summary());
    }, 80);
  }

  function set(item, fields) {
    Object.assign(item, fields);
    notify();
  }

  function persistable(item) {
    return {
      key: item.key, userId, name: item.name, size: item.size, lastModified: item.lastModified, relPath: item.relPath,
      type: item.type, sha256: item.sha256, uploadId: item.uploadId, token: item.token, expires: item.expires,
      batchId: item.batchId, addedAt: item.addedAt, finishSent: !!item.finishSent,
    };
  }

  let blobBytes = 0;
  function save(item, { withBlob = false } = {}) {
    if (userId === null || TERMINAL.has(item.status)) return;
    const rec = persistable(item);
    if (withBlob && item.file && item.size <= persist.BLOB_MAX && blobBytes + item.size <= persist.BLOB_BUDGET) {
      rec.blob = item.file;
      blobBytes += item.size;
      item.blobSaved = true;
    }
    if (!withBlob) {
      persist.patchItem(item.key, rec);
      return;
    }
    persist.putItem(rec);
  }

  function forget(item) {
    if (item.blobSaved) blobBytes -= item.size;
    item.blobSaved = false;
    persist.deleteItem(item.key);
  }

  // --- adding ---

  /**
   * Queues files as one batch.
   * @param {File[]} files
   * @param {{ relPaths?: string[], options?: { event?: {mode:'none'|'existing'|'new', id?, name?}, tags?: number[] } }} [o]
   * @returns {{ batchId: string, added: number, skipped: number, reattached: number }}
   */
  function add(files, { relPaths = [], options = {} } = {}) {
    const batchId = newKey();
    const batch = newBatch(batchId, structuredCloneSafe(options));
    let added = 0;
    let skipped = 0;
    let reattached = 0;
    files.forEach((file, i) => {
      // A file the user re-selects after a reload continues its old upload.
      const waiting = [...items.values()].find((it) => it.status === 'needs-file' && it.name === file.name && it.size === file.size && it.lastModified === file.lastModified);
      if (waiting) {
        set(waiting, { file, status: waiting.sha256 ? 'hashed' : 'queued', error: null });
        save(waiting, { withBlob: true });
        reattached += 1;
        return;
      }
      const item = {
        key: newKey(), file, name: file.name, size: file.size, lastModified: file.lastModified, type: file.type,
        relPath: relPaths[i] || file.webkitRelativePath || '', batchId, addedAt: Date.now(),
        status: 'queued', hashed: 0, offset: 0, sha256: null, uploadId: null, token: null, expires: null,
        mediaId: null, error: null, attempts: 0, retryAt: null, controller: null, resumeTo: null,
      };
      if (!isMediaFile(file)) {
        item.status = 'skipped';
        item.error = 'unsupported';
        skipped += 1;
      } else if (file.size === 0) {
        item.status = 'skipped';
        item.error = 'empty';
        skipped += 1;
      } else {
        added += 1;
      }
      items.set(item.key, item);
      save(item, { withBlob: true });
    });
    if (added > 0) {
      batches.set(batchId, batch);
      saveBatch(batch);
    }
    notify();
    pump();
    return { batchId, added, skipped, reattached };
  }

  function structuredCloneSafe(v) {
    try {
      return structuredClone(v);
    } catch {
      return JSON.parse(JSON.stringify(v ?? {}));
    }
  }

  // --- scheduling ---

  function count(status) {
    let n = 0;
    for (const it of items.values()) if (it.status === status) n += 1;
    return n;
  }

  function pump() {
    if (pausedAll || authWait) return;
    // Hashing.
    let hashing = count('hashing');
    for (const it of items.values()) {
      if (hashing >= HASH_WORKERS) break;
      if (it.status === 'queued' && it.file) {
        hashing += 1;
        startHash(it);
      }
    }
    // Checking (batched).
    if (count('hashed') > 0 && !checkTimer && Date.now() >= checkBlockedUntil) {
      checkTimer = setTimeout(() => {
        checkTimer = null;
        runCheck();
      }, 150);
    }
    // Transfers.
    // Transfers backing off still hold their slot (no stampede after an outage).
    let active = count('uploading') + count('finishing') + count('creating') + count('waiting');
    for (const it of items.values()) {
      if (active >= UPLOAD_CONCURRENCY) break;
      if (it.status === 'ready') {
        active += 1;
        transfer(it);
      }
    }
    maybeSettleBatches();
  }

  async function startHash(item) {
    const controller = new AbortController();
    set(item, { status: 'hashing', hashed: 0, controller, error: null });
    try {
      const sha = await hashPool.hash(item.file, { signal: controller.signal, onProgress: (done) => set(item, { hashed: done }) });
      if (item.status !== 'hashing') return;
      // The same content twice in the queue: upload it once.
      const twin = [...items.values()].find((it) => it !== item && it.sha256 === sha && it.size === item.size && !TERMINAL.has(it.status));
      if (twin) {
        settle(item, 'skipped', { sha256: sha, hashed: item.size, error: 'twin', twinOf: twin.key });
        return;
      }
      set(item, { sha256: sha, hashed: item.size, status: 'hashed', controller: null });
      save(item);
    } catch (e) {
      if (item.status !== 'hashing') return; // paused/cancelled meanwhile
      if (isAbort(e)) return;
      // A file that cannot be read (deleted/moved since it was chosen).
      set(item, { status: 'failed', error: 'read', controller: null });
      forget(item);
    } finally {
      pump();
    }
  }

  async function runCheck() {
    const pending = [...items.values()].filter((it) => it.status === 'hashed').slice(0, CHECK_BATCH);
    if (!pending.length) return;
    for (const it of pending) set(it, { status: 'checking' });
    let res;
    try {
      res = await api.post('/uploads/check', { items: pending.map((it) => ({ sha256: it.sha256, size: it.size })) });
    } catch (e) {
      for (const it of pending) if (it.status === 'checking') set(it, { status: 'hashed' });
      if (e instanceof ApiError && e.code === 'unauthenticated') {
        // The session expired: keep everything (persisted) and wait for a login.
        waitForLogin();
        return;
      }
      if (!retryable(e)) {
        for (const it of pending) if (it.status === 'hashed') fail(it, e);
      } else {
        // Back off further on each failed check (reset by a successful one).
        checkAttempts += 1;
        checkBlockedUntil = Date.now() + backoff(checkAttempts, e);
        setTimeout(pump, checkBlockedUntil - Date.now());
        return;
      }
      pump();
      return;
    }
    checkAttempts = 0;
    const results = res?.items ?? [];
    pending.forEach((it, i) => {
      if (it.status !== 'checking') return;
      const r = results[i];
      if (!r) {
        set(it, { status: 'ready' });
      } else if (r.status === 'known') {
        if (r.ignored) settle(it, 'ignored', { mediaId: null });
        else settle(it, knownStatus(it), { mediaId: r.media_id ?? null });
      } else if (r.status === 'partial') {
        // Keep a stored token only when it belongs to this very upload.
        const token = it.uploadId === r.upload_id ? it.token : null;
        set(it, { status: 'ready', uploadId: r.upload_id, token, offset: r.offset ?? 0 });
      } else {
        set(it, { status: 'ready', uploadId: null, token: null, offset: 0 });
      }
    });
    pump();
  }

  function backoff(attempt, e) {
    const base = Math.min(BACKOFF_MAX_MS, 1000 * 2 ** Math.max(0, attempt - 1));
    const jitter = base * 0.2 * Math.random();
    const after = e instanceof ApiError && e.retryAfter ? e.retryAfter * 1000 : 0;
    return Math.max(base + jitter, after);
  }

  function settle(item, status, fields = {}) {
    set(item, { ...fields, status, controller: null, retryAt: null });
    if (status === 'imported') lastImportAt = Date.now();
    noteInBatch(item);
    forget(item);
    settleTwins(item);
  }

  /** Copies of the same content skipped as twins follow the original's outcome. */
  function settleTwins(original) {
    for (const tw of items.values()) {
      if (tw.status !== 'skipped' || tw.twinOf !== original.key) continue;
      if (SUCCESS.has(original.status) && original.mediaId) {
        set(tw, { status: 'known', mediaId: original.mediaId, twinOf: null, error: null });
        // Newly imported content: the twin's batch gives it its event too.
        noteInBatch(tw, original.status === 'imported');
      } else if ((original.status === 'failed' || original.status === 'cancelled') && tw.file) {
        // The original did not make it: upload this copy instead.
        set(tw, { status: 'hashed', twinOf: null, error: null });
        save(tw, { withBlob: true });
      }
    }
  }

  /** "Already in the library" after our own finish was sent means we imported it. */
  const knownStatus = (item) => (item.finishSent ? 'imported' : 'known');

  function fail(item, e) {
    set(item, { status: 'failed', error: e, controller: null, retryAt: null });
    // Not resumed after a reload (retry() persists it again).
    forget(item);
    settleTwins(item);
  }

  // --- the transfer of one file ---

  async function create(item, signal) {
    set(item, { status: 'creating' });
    const res = await request('POST', '/uploads', {
      body: {
        sha256: item.sha256,
        size: item.size,
        file_name: item.name,
        mtime: Number.isFinite(item.lastModified) && item.lastModified > 0 ? new Date(item.lastModified).toISOString().replace(/\.\d{3}Z$/, 'Z') : null,
        client_meta: {},
      },
      raw: true,
      signal,
    });
    const body = await res.json();
    if (body.state === 'known') {
      return { known: body.media_id };
    }
    const token = res.headers.get('upload-token');
    if (!token) throw new ApiError({ status: res.status, code: 'internal', message: 'no Upload-Token header' });
    set(item, { uploadId: body.id, token, offset: body.offset ?? 0, expires: body.expires ?? null });
    save(item);
    return {};
  }

  async function headOffset(item, signal) {
    const res = await request('HEAD', `/uploads/${item.uploadId}`, {
      headers: { 'Upload-Token': item.token }, raw: true, auth: false, reauth: false, signal,
    });
    const off = Number(res.headers.get('upload-offset'));
    if (!Number.isFinite(off)) throw new ApiError({ status: res.status, code: 'internal', message: 'no Upload-Offset' });
    return off;
  }

  async function patchChunk(item, signal) {
    const start = item.offset;
    const end = Math.min(item.size, start + chunkSize);
    const t0 = performance.now();
    const res = await request('PATCH', `/uploads/${item.uploadId}`, {
      body: item.file.slice(start, end),
      headers: {
        'Upload-Token': item.token,
        'Upload-Offset': String(start),
        'Content-Type': 'application/offset+octet-stream',
      },
      raw: true, auth: false, reauth: false, signal,
    });
    const took = performance.now() - t0;
    // Adapt the chunk size so a chunk takes about CHUNK_TARGET_MS.
    if (end - start === chunkSize) {
      if (took < CHUNK_TARGET_MS / 2) chunkSize = Math.min(MAX_CHUNK, chunkSize * 2);
      else if (took > CHUNK_TARGET_MS * 2) chunkSize = Math.max(MIN_CHUNK, chunkSize / 2);
    }
    const off = Number(res.headers.get('upload-offset'));
    return Number.isFinite(off) ? off : end;
  }

  async function finish(item, signal) {
    set(item, { status: 'finishing' });
    if (!item.finishSent) {
      item.finishSent = true;
      save(item);
    }
    return request('POST', `/uploads/${item.uploadId}/finish`, {
      body: {}, headers: { 'Upload-Token': item.token }, auth: false, reauth: false, signal,
    });
  }

  async function transfer(item) {
    const controller = new AbortController();
    const { signal } = controller;
    set(item, { controller, status: 'creating', error: null, retryAt: null });
    // With a token kept from before (pause, reload) ask the server what it has.
    let needHead = !!item.token;
    try {
      for (;;) {
        try {
          if (!item.token) {
            const r = await create(item, signal);
            if (r.known !== undefined) {
              settle(item, knownStatus(item), { mediaId: r.known });
              return;
            }
            needHead = false;
          } else if (needHead && item.offset < item.size) {
            // (With every byte sent only finish is left: it is idempotent, and a
            // finished upload's token no longer answers HEAD.)
            set(item, { offset: await headOffset(item, signal) });
            needHead = false;
          }
          set(item, { status: 'uploading' });
          while (item.offset < item.size) {
            const off = await patchChunk(item, signal);
            set(item, { offset: off, attempts: 0, tokenRenewals: 0 });
          }
          const done = await finish(item, signal);
          settle(item, done?.state === 'duplicate' ? 'duplicate' : 'imported', { mediaId: done?.media_id ?? null });
          return;
        } catch (e) {
          if (isAbort(e)) throw e;
          const code = e instanceof ApiError ? e.code : null;
          const status = e instanceof ApiError ? e.status : 0;
          if (code === 'upload_offset_mismatch') {
            const off = Number(e.details?.offset);
            if (Number.isFinite(off)) {
              set(item, { offset: off });
              continue;
            }
            needHead = true;
            continue;
          }
          if (code === 'upload_incomplete') {
            const off = Number(e.details?.offset);
            if (Number.isFinite(off)) set(item, { offset: off });
            else needHead = true;
            continue;
          }
          if (code === 'content_ignored') {
            settle(item, 'ignored');
            return;
          }
          if (code === 'upload_hash_mismatch') {
            // The file changed since it was hashed: hash again and start over (once).
            if (item.rehashed) throw e;
            set(item, { rehashed: true, sha256: null, uploadId: null, token: null, offset: 0, status: 'queued', controller: null });
            save(item);
            return;
          }
          if (code === 'unauthenticated' && !item.token) {
            // The session itself expired: back to the queue until a login.
            set(item, { status: 'ready', controller: null });
            waitForLogin();
            return;
          }
          if (status === 401 || code === 'upload_token_invalid' || status === 410 || code === 'upload_expired') {
            // Token lost/expired or upload discarded: POST /uploads again (same id
            // and offset when the server still has it, else a fresh upload).
            if ((item.tokenRenewals ?? 0) >= 2) throw e;
            item.tokenRenewals = (item.tokenRenewals ?? 0) + 1;
            set(item, { token: null, offset: 0 });
            continue;
          }
          if (!retryable(e)) throw e;
          const attempts = item.attempts + 1;
          if (attempts >= MAX_ATTEMPTS) throw e;
          const wait = backoff(attempts, e);
          set(item, { attempts, status: 'waiting', retryAt: Date.now() + wait, error: e });
          await sleep(wait, signal);
          set(item, { status: 'uploading', retryAt: null });
          // After a broken connection the server kept what arrived: ask for the offset.
          needHead = !!item.token;
        }
      }
    } catch (e) {
      if (isAbort(e)) return; // paused or cancelled: the caller set the status
      fail(item, e);
    } finally {
      if (item.controller === controller) item.controller = null;
      pump();
    }
  }

  // --- batches ---

  // A batch remembers the media of its settled files (persisted, so a reload in
  // between loses nothing) and which of them already got the event / the tags. The
  // options are applied whenever all current members are settled; a file retried
  // later is applied when it succeeds. A failed application blocks the batch until
  // retryBatch() (the upload page offers it); nothing already done is redone.

  function batchRecord(b) {
    return {
      id: b.id, userId, options: b.options, createdAt: b.createdAt, imported: b.imported, withMedia: b.withMedia,
      eventDone: b.eventDone, tagsDone: b.tagsDone, eventId: b.eventId, eventName: b.eventName,
    };
  }

  function saveBatch(b) {
    if (userId !== null) persist.putBatch(batchRecord(b));
  }

  function newBatch(id, options, createdAt = Date.now(), rec = {}) {
    return {
      id, options, createdAt, imported: rec.imported ?? [], withMedia: rec.withMedia ?? [], eventDone: rec.eventDone ?? [],
      tagsDone: rec.tagsDone ?? [], eventId: rec.eventId ?? null, eventName: rec.eventName ?? null,
      applied: false, applying: false, blocked: false, error: null, result: null,
    };
  }

  function pendingOf(batch) {
    const { event, tags } = batch.options ?? {};
    const wantEvent = event?.mode === 'new' || (event?.mode === 'existing' && event.id);
    const ev = wantEvent ? batch.imported.filter((id) => !batch.eventDone.includes(id)) : [];
    const tg = Array.isArray(tags) && tags.length ? batch.withMedia.filter((id) => !batch.tagsDone.includes(id)) : [];
    return { ev, tg };
  }

  function batchResult(batch) {
    const { event } = batch.options ?? {};
    const evId = batch.eventId ?? (event?.mode === 'existing' ? Number(event.id) : null);
    return {
      imported: batch.imported.length,
      event: evId && batch.eventDone.length ? { id: evId, name: batch.eventName ?? event?.label ?? event?.name ?? null } : null,
      tagged: batch.tagsDone.length,
      error: batch.error,
    };
  }

  async function maybeSettleBatches() {
    for (const batch of batches.values()) {
      if (batch.applying || batch.blocked) continue;
      const members = [...items.values()].filter((it) => it.batchId === batch.id);
      if (members.some((it) => !TERMINAL.has(it.status))) continue;
      const { ev, tg } = pendingOf(batch);
      if (!ev.length && !tg.length) {
        if (!batch.applied) {
          batch.applied = true;
          batch.result = batchResult(batch);
          persist.deleteBatch(batch.id);
          notify();
        }
        continue;
      }
      batch.applying = true;
      batch.applied = false;
      try {
        await applyBatch(batch, ev, tg);
        batch.error = null;
      } catch (e) {
        if (e instanceof ApiError && e.code === 'unauthenticated') {
          // Applied again after the next login (nothing done twice: progress is kept).
          waitForLogin();
        } else {
          batch.error = e;
          batch.blocked = true;
        }
      } finally {
        batch.applying = false;
        batch.result = batchResult(batch);
        saveBatch(batch);
        notify();
      }
      if (!batch.blocked) pump();
    }
  }

  async function applyBatch(batch, evIds, tagIds) {
    const { event, tags } = batch.options ?? {};
    if (evIds.length) {
      if (event.mode === 'new' && !batch.eventId) {
        const ev = await api.post('/events', { name: event.name || null, media: evIds });
        batch.eventId = ev.id;
        batch.eventName = ev.name ?? null;
        // Later batches with the same "new event" option join this event instead of
        // creating one more event of the same name.
        const cur = optionsStore.get().event;
        if (cur.mode === 'new' && (cur.name ?? '') === (event.name ?? '')) {
          setBatchOptions({ event: { mode: 'existing', id: ev.id, label: ev.name || event.name || `#${ev.id}` } });
        }
      } else {
        await api.post('/media/bulk', { media: evIds, op: 'set_event', args: { event: Number(batch.eventId ?? event.id) } });
      }
      batch.eventDone.push(...evIds);
      saveBatch(batch);
    }
    if (tagIds.length) {
      await api.post('/media/bulk', { media: tagIds, op: 'add_tags', args: { tags } });
      batch.tagsDone.push(...tagIds);
    }
    bus.emit('media:changed', { ids: [...new Set([...evIds, ...tagIds])] });
  }

  /** Applies a batch's options again after a failure. */
  function retryBatch(id) {
    const b = batches.get(id);
    if (!b) return;
    b.blocked = false;
    b.error = null;
    notify();
    pump();
  }

  /** Records a settled file's media in its batch (`asImported`: a twin of an imported file). */
  function noteInBatch(item, asImported = false) {
    const b = batches.get(item.batchId);
    if (!b || !item.mediaId || !SUCCESS.has(item.status)) return;
    if (!b.withMedia.includes(item.mediaId)) b.withMedia.push(item.mediaId);
    if ((item.status === 'imported' || asImported) && !b.imported.includes(item.mediaId)) b.imported.push(item.mediaId);
    saveBatch(b);
  }

  /** Forgets a batch whose options cannot be applied (the user dismissed it). */
  function dismissBatch(id) {
    batches.delete(id);
    persist.deleteBatch(id);
    notify();
  }

  // An expired session pauses the queue; the next login (auth:changed) resumes it.
  function waitForLogin() {
    if (authWait) return;
    authWait = true;
    notify();
  }
  bus.on('auth:changed', ({ user }) => {
    if (!user) return;
    if (userId !== null && user.id !== userId) {
      // Another user signed in: never send the previous user's files with this
      // session. Drop the in-memory queue (its records stay with their owner in
      // IndexedDB until that user signs in again) and load this user's.
      for (const it of items.values()) it.controller?.abort();
      items.clear();
      batches.clear();
      authWait = false;
      restored = false;
      notify();
      restore(user.id).catch((e) => console.warn('upload restore failed', e));
      return;
    }
    if (!authWait) return;
    authWait = false;
    notify();
    pump();
  });

  // --- controls ---

  function pause(key) {
    const it = items.get(key);
    if (!it || TERMINAL.has(it.status) || it.status === 'paused' || it.status === 'needs-file') return;
    const resumeTo = it.status === 'hashing' || it.status === 'queued' ? 'queued' : it.status === 'hashed' || it.status === 'checking' ? 'hashed' : 'ready';
    const c = it.controller;
    set(it, { status: 'paused', resumeTo, controller: null, retryAt: null });
    c?.abort();
    pump();
  }

  function resume(key) {
    const it = items.get(key);
    if (!it || it.status !== 'paused') return;
    set(it, { status: it.resumeTo ?? 'queued', resumeTo: null, attempts: 0 });
    pump();
  }

  /**
   * Discards the server side of an unfinished upload (DELETE /uploads/{id}): the
   * staged bytes go at once instead of waiting for the upload to expire. Best
   * effort — 404 (expired) and 409 (already importing) are expected answers.
   */
  function discardRemote(uploadId, token) {
    if (!uploadId || !token) return;
    request('DELETE', `/uploads/${uploadId}`, { headers: { 'Upload-Token': token }, auth: false, reauth: false })
      .catch((e) => {
        if (!(e instanceof ApiError && (e.status === 404 || e.status === 409 || e.status === 410))) console.warn('upload discard failed', e?.code ?? e);
      });
  }

  function cancel(key) {
    const it = items.get(key);
    if (!it || TERMINAL.has(it.status)) return;
    const c = it.controller;
    const { uploadId, token } = it;
    settle(it, 'cancelled');
    c?.abort();
    // (After a finish the server answers 409 while importing: nothing is lost.)
    discardRemote(uploadId, token);
    pump();
  }

  function retry(key) {
    const it = items.get(key);
    if (!it || it.status !== 'failed' || !it.file) return;
    set(it, { status: it.sha256 ? 'hashed' : 'queued', error: null, attempts: 0, tokenRenewals: 0 });
    save(it, { withBlob: true });
    // Its batch applies the options to it once it succeeds (maybeSettleBatches).
    pump();
  }

  function pauseAll() {
    pausedAll = true;
    for (const it of items.values()) pause(it.key);
    notify();
  }

  function resumeAll() {
    pausedAll = false;
    for (const it of items.values()) if (it.status === 'paused') set(it, { status: it.resumeTo ?? 'queued', resumeTo: null, attempts: 0 });
    notify();
    pump();
  }

  function retryFailed() {
    for (const it of items.values()) if (it.status === 'failed') retry(it.key);
  }

  /** Removes settled items from the list. */
  function clearFinished() {
    for (const [k, it] of items) if (TERMINAL.has(it.status)) items.delete(k);
    for (const [id, b] of batches) if (b.applied) batches.delete(id);
    notify();
  }

  /** Forgets an item that waits for its file after a reload. */
  function discard(key) {
    const it = items.get(key);
    if (!it || it.status !== 'needs-file') return;
    const { uploadId, token } = it;
    settle(it, 'cancelled');
    discardRemote(uploadId, token);
    pump();
  }

  // --- reload recovery ---

  /** Loads the persisted uploads of `uid` (once per page). */
  async function restore(uid) {
    if (restored && userId === uid) return;
    restored = true;
    userId = uid;
    const { items: recs, batches: bs } = await persist.loadFor(uid);
    for (const b of bs) {
      if (!batches.has(b.id)) batches.set(b.id, newBatch(b.id, b.options, b.createdAt, b));
    }
    for (const r of recs) {
      if (items.has(r.key)) continue;
      const file = r.blob instanceof Blob ? r.blob : null;
      if (file) blobBytes += r.size;
      items.set(r.key, {
        key: r.key, file, name: r.name, size: r.size, lastModified: r.lastModified, type: r.type, relPath: r.relPath ?? '',
        batchId: r.batchId, addedAt: r.addedAt ?? Date.now(), blobSaved: !!file,
        status: file ? (r.sha256 ? 'hashed' : 'queued') : 'needs-file',
        hashed: r.sha256 ? r.size : 0, offset: 0, sha256: r.sha256 ?? null, uploadId: r.uploadId ?? null, token: r.token ?? null,
        expires: r.expires ?? null, mediaId: null, error: null, attempts: 0, retryAt: null, controller: null, resumeTo: null,
        restored: true, finishSent: !!r.finishSent,
      });
    }
    // Batches whose items are all gone and that have nothing left to apply are dropped.
    for (const [id, b] of batches) {
      const { ev, tg } = pendingOf(b);
      if (!ev.length && !tg.length && ![...items.values()].some((it) => it.batchId === id)) {
        batches.delete(id);
        persist.deleteBatch(id);
      }
    }
    notify();
    pump();
  }

  /** Sets the user whose uploads are persisted (null: none). */
  function setUser(uid) {
    if (uid !== userId) restored = false;
    userId = uid;
  }

  // --- reading ---

  function list() {
    return [...items.values()];
  }

  function summary() {
    let total = 0;
    let done = 0;
    let files = 0;
    let settled = 0;
    let active = 0;
    let failed = 0;
    let waiting = 0;
    for (const it of items.values()) {
      if (it.status === 'skipped') continue;
      files += 1;
      if (TERMINAL.has(it.status)) {
        settled += 1;
        if (it.status === 'failed') failed += 1;
      } else if (it.status === 'needs-file') {
        waiting += 1;
      } else if (it.status !== 'paused') {
        active += 1;
      }
      if (it.status === 'cancelled') continue;
      // Hashing counts for a quarter, transferring for the rest.
      total += it.size;
      if (TERMINAL.has(it.status)) done += it.size;
      else done += Math.min(it.size, (it.hashed || 0) * 0.25 + (it.offset || 0) * 0.75);
    }
    return {
      files, settled, active, failed, waiting,
      progress: total ? done / total : files && settled === files ? 1 : 0,
      paused: pausedAll,
      loginNeeded: authWait,
      lastImportAt,
    };
  }

  function batchList() {
    return [...batches.values()];
  }

  return {
    add, pause, resume, cancel, retry, pauseAll, resumeAll, retryFailed, clearFinished, discard, retryBatch, dismissBatch,
    restore, setUser, list, summary, batches: batchList,
    get paused() {
      return pausedAll;
    },
    subscribe: (fn) => store.subscribe(fn),
    /** Hashes a blob in the worker pool (used by the smoke tests). */
    hashBlob: (blob) => hashPool.hash(blob),
    selftest: (cases) => hashPool.selftest(cases),
  };
}

/** The page-wide upload engine. */
export const uploads = createEngine();
