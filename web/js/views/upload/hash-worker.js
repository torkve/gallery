// Hash worker (module worker): SHA-256 of a File/Blob, streamed in slices so the
// whole file is never in memory.
//
//   const w = new Worker(new URL('./hash-worker.js', import.meta.url), { type: 'module' });
//   w.postMessage({ type: 'hash', id: 7, blob: file });
//   w.onmessage = ({ data }) => …   // { type: 'progress', id, done } | { type: 'done', id, sha256 }
//                                    // | { type: 'error', id, message }
//   w.postMessage({ type: 'cancel', id: 7 });
//
// Also answers { type: 'selftest', id, cases: [{ data: Uint8Array, chunk: n }] }
// with { type: 'selftest', id, results: [hex, …] } (the smoke tests use it to check
// the worker path against crypto.subtle).

import { Sha256 } from './sha256.js';

const SLICE = 4 * 1024 * 1024;
const cancelled = new Set();

async function hashBlob(id, blob) {
  const h = new Sha256();
  let done = 0;
  let lastReport = 0;
  while (done < blob.size) {
    if (cancelled.has(id)) {
      cancelled.delete(id);
      self.postMessage({ type: 'cancelled', id });
      return;
    }
    const end = Math.min(blob.size, done + SLICE);
    const buf = await blob.slice(done, end).arrayBuffer();
    h.update(new Uint8Array(buf));
    done = end;
    const now = Date.now();
    if (now - lastReport > 100 || done === blob.size) {
      lastReport = now;
      self.postMessage({ type: 'progress', id, done });
    }
  }
  cancelled.delete(id);
  self.postMessage({ type: 'done', id, sha256: h.hex() });
}

self.addEventListener('message', (e) => {
  const msg = e.data ?? {};
  if (msg.type === 'cancel') {
    cancelled.add(msg.id);
  } else if (msg.type === 'hash') {
    hashBlob(msg.id, msg.blob).catch((err) => {
      cancelled.delete(msg.id);
      self.postMessage({ type: 'error', id: msg.id, message: String(err?.message ?? err) });
    });
  } else if (msg.type === 'selftest') {
    const results = (msg.cases ?? []).map(({ data, chunk }) => {
      const h = new Sha256();
      const step = Math.max(1, chunk | 0);
      for (let p = 0; p < data.length; p += step) h.update(data.subarray(p, p + step));
      return h.hex();
    });
    self.postMessage({ type: 'selftest', id: msg.id, results });
  }
});
