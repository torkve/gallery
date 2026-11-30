// Options applied to the next upload batch (set on the upload page, also used by
// drops anywhere): target event (none / existing / new) and tags. Kept for the tab
// in sessionStorage.
//
//   batchOptions()  → { event: { mode, id?, name?, label? }, tags: [ids], tagNames: {id: path} }
//   setBatchOptions(patch)

import { createStore } from '../../core/store.js';

const KEY = 'gallery.upload.options';

function initial() {
  try {
    const v = JSON.parse(sessionStorage.getItem(KEY) ?? 'null');
    if (v && typeof v === 'object') return { event: v.event ?? { mode: 'none' }, tags: Array.isArray(v.tags) ? v.tags : [], tagNames: v.tagNames ?? {} };
  } catch {
    // ignore
  }
  return { event: { mode: 'none' }, tags: [], tagNames: {} };
}

export const optionsStore = createStore(initial());

export function batchOptions() {
  const o = optionsStore.get();
  return { event: { ...o.event }, tags: [...o.tags] };
}

export function setBatchOptions(patch) {
  optionsStore.set(patch);
  try {
    sessionStorage.setItem(KEY, JSON.stringify(optionsStore.get()));
  } catch {
    // ignore
  }
}
