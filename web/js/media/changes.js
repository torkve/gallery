// One shared follower of `GET /changes` for every open grid.
//
//   const off = followChanges(({ media, reset }) => …);   // media: Map id → op
//
// The first poll starts from `GET /changes/head`; views load their data after
// `changesReady()` (the head is known), so every change newer than the head is
// reported and every older one is already in what they loaded.
// Polls every POLL_MS while the page is visible and right away when it becomes
// visible again.

import { api, isAbort } from '../core/api.js';
import { session } from '../core/session.js';

const POLL_MS = 15000;
const listeners = new Set();
let cursor = null; // null until the head position is known
let cursorUser = null; // whose feed `cursor` belongs to
// Views loaded data without a known start position (the head could not be read):
// once the head is known, they must reload everything (a `reset`).
let loadedWithoutHead = false;
let timer = 0;
let running = null;
let controller = null;

function deliver(ev) {
  for (const fn of Array.from(listeners)) {
    try {
      fn(ev);
    } catch (e) {
      console.error('changes listener failed', e);
    }
  }
}

async function poll() {
  if (running) return running;
  controller = new AbortController();
  const signal = controller.signal;
  running = (async () => {
    const uid = session.get().user?.id ?? null;
    if (cursor === null || cursorUser !== uid) {
      // Start at the head: nothing older needs to be reported.
      const head = await api.get('/changes/head', { signal, auth: false });
      cursor = Number.isInteger(head?.cursor) ? head.cursor : 0;
      cursorUser = uid;
      if (loadedWithoutHead) {
        loadedWithoutHead = false;
        deliver({ media: new Map(), reset: true });
      }
      return;
    }
    let since = cursor;
    const media = new Map();
    let reset = false;
    for (let guard = 0; guard < 10000; guard++) {
      const res = await api.get('/changes', { query: { since, limit: 500 }, signal, auth: false });
      if (res.reset) reset = true;
      for (const c of res.items ?? []) {
        if (c.entity === 'media') media.set(c.id, c.op);
      }
      since = res.cursor ?? since;
      if (!res.more) break;
    }
    cursor = since;
    if (media.size || reset) deliver({ media, reset });
  })()
    .catch((e) => {
      if (!isAbort(e)) console.warn('changes: poll failed', e?.code ?? e);
    })
    .finally(() => {
      running = null;
      controller = null;
    });
  return running;
}

function schedule() {
  clearTimeout(timer);
  if (!listeners.size) return;
  timer = setTimeout(async () => {
    if (document.visibilityState === 'visible') await poll();
    schedule();
  }, POLL_MS);
}

function onVisible() {
  if (document.visibilityState === 'visible' && listeners.size) {
    poll().then(schedule);
  }
}

/**
 * Subscribes to media changes made elsewhere (other tabs, devices, the server).
 * @param {(ev: { media: Map<number, 'insert'|'update'|'delete'>, reset: boolean }) => void} fn
 * @returns {() => void} unsubscribe
 */
export function followChanges(fn) {
  listeners.add(fn);
  if (listeners.size === 1) {
    document.addEventListener('visibilitychange', onVisible);
    poll().then(schedule);
  }
  return () => {
    listeners.delete(fn);
    if (!listeners.size) {
      clearTimeout(timer);
      controller?.abort();
      document.removeEventListener('visibilitychange', onVisible);
    }
  };
}

/**
 * Resolves once the starting position is known (or could not be read): load the
 * data a follower shows after this, so no change falls between the two.
 */
export async function changesReady() {
  const known = () => cursor !== null && cursorUser === (session.get().user?.id ?? null);
  // A failed or aborted head read is retried a few times (once only while the head is
  // known to be unavailable: a reset follows when it is read).
  const attempts = loadedWithoutHead ? 1 : 3;
  for (let attempt = 0; attempt < attempts && !known(); attempt++) {
    if (attempt) await new Promise((r) => setTimeout(r, 500 * attempt));
    await (running ?? poll());
  }
  // Still unknown (offline): the data is loaded anyway, and reloaded once the head is known.
  if (!known()) loadedWithoutHead = true;
}

/** Polls now (tests, "refresh" buttons); resolves when done. */
export function pollChangesNow() {
  return poll();
}
