// IndexedDB persistence of in-flight uploads, so a page reload does not lose them.
//
// What survives a reload (honestly):
// - Always: the file's identity (name, size, lastModified, folder path), its SHA-256
//   once hashed, the server upload id/token, and the batch options (event, tags).
// - The file *bytes* only for small files: a File cannot be re-opened after a reload
//   without the File System Access API (not available in Firefox), so the only way
//   to keep it is to copy it into IndexedDB. That is done for files up to
//   BLOB_MAX bytes while the total stays under BLOB_BUDGET; those resume on their own.
// - Larger files come back as "select the file again": choosing or dropping the
//   same file (same name, size and modification time) re-attaches it and the upload
//   continues from the server's offset (HEAD /uploads/{id}). The server verifies the
//   SHA-256 at the end, so a different file with the same name cannot slip in.
//
// Everything is best-effort: without IndexedDB (some private modes) nothing persists.

const DB_NAME = 'gallery-uploads';
const DB_VERSION = 1;
export const BLOB_MAX = 64 * 1024 * 1024;
export const BLOB_BUDGET = 512 * 1024 * 1024;

let dbPromise = null;

function open() {
  if (dbPromise) return dbPromise;
  dbPromise = new Promise((resolve) => {
    let req;
    try {
      req = indexedDB.open(DB_NAME, DB_VERSION);
    } catch {
      resolve(null);
      return;
    }
    req.onupgradeneeded = () => {
      const db = req.result;
      if (!db.objectStoreNames.contains('items')) db.createObjectStore('items', { keyPath: 'key' });
      if (!db.objectStoreNames.contains('batches')) db.createObjectStore('batches', { keyPath: 'id' });
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => resolve(null);
    req.onblocked = () => resolve(null);
  });
  return dbPromise;
}

function tx(store, mode, fn) {
  return open().then((db) => {
    if (!db) return undefined;
    return new Promise((resolve) => {
      let result;
      let t;
      try {
        t = db.transaction(store, mode);
        result = fn(t.objectStore(store));
      } catch (e) {
        console.warn('upload persistence failed', e);
        resolve(undefined);
        return;
      }
      t.oncomplete = () => resolve(result?.result ?? result);
      t.onerror = () => resolve(undefined);
      t.onabort = () => resolve(undefined);
    });
  });
}

/** Saves (replaces) an item record. */
export function putItem(record) {
  return tx('items', 'readwrite', (s) => s.put(record));
}

/** Merges fields into a stored item record (no-op when it is gone). */
export function patchItem(key, fields) {
  return tx('items', 'readwrite', (s) => {
    const r = s.get(key);
    r.onsuccess = () => {
      if (r.result) s.put({ ...r.result, ...fields });
    };
  });
}

export function deleteItem(key) {
  return tx('items', 'readwrite', (s) => s.delete(key));
}

export function putBatch(record) {
  return tx('batches', 'readwrite', (s) => s.put(record));
}

export function deleteBatch(id) {
  return tx('batches', 'readwrite', (s) => s.delete(id));
}

function all(store) {
  return tx(store, 'readonly', (s) => s.getAll()).then((v) => (Array.isArray(v) ? v : []));
}

/**
 * Stored items and batches of `userId`; records of other users are deleted (a
 * shared browser must not resume someone else's uploads).
 */
export async function loadFor(userId) {
  const [items, batches] = await Promise.all([all('items'), all('batches')]);
  const mine = items.filter((r) => r.userId === userId);
  const myBatches = batches.filter((b) => b.userId === userId);
  for (const r of items) if (r.userId !== userId) deleteItem(r.key);
  for (const b of batches) if (b.userId !== userId) deleteBatch(b.id);
  return { items: mine, batches: myBatches };
}

/** Deletes everything (tests, logout of another user). */
export function clearAll() {
  return Promise.all([tx('items', 'readwrite', (s) => s.clear()), tx('batches', 'readwrite', (s) => s.clear())]);
}
