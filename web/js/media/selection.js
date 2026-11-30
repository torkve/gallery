// Selection model shared by media grids (see js/media/README.txt).
//
//   const sel = createSelection();
//   sel.toggle(5); sel.add([6, 7]); sel.has(6); sel.size; sel.ids();
//   const off = sel.subscribe((s) => render(s.size));
//
// Ids are media ids (numbers). `anchor` is the index of the last plain/ctrl click
// (the base of a shift-range); the grid maintains it.

/** The bulk API accepts at most this many ids per request. */
export const MAX_SELECTION = 10000;

export function createSelection() {
  const set = new Set();
  const subs = new Set();
  let batching = 0;
  let dirty = false;

  const api = {
    /** Index of the range anchor (grid-maintained) or null. */
    anchor: null,
    get size() {
      return set.size;
    },
    has(id) {
      return set.has(id);
    },
    /** Selected ids in insertion order. */
    ids() {
      return Array.from(set);
    },
    add(ids) {
      let changed = false;
      for (const id of asList(ids)) {
        if (set.size >= MAX_SELECTION) break;
        if (!set.has(id)) {
          set.add(id);
          changed = true;
        }
      }
      if (changed) notify();
      return api;
    },
    remove(ids) {
      let changed = false;
      for (const id of asList(ids)) if (set.delete(id)) changed = true;
      if (changed) notify();
      return api;
    },
    toggle(id, on) {
      const want = on ?? !set.has(id);
      if (want) api.add([id]);
      else api.remove([id]);
      return want;
    },
    set(ids) {
      set.clear();
      for (const id of asList(ids)) {
        if (set.size >= MAX_SELECTION) break;
        set.add(id);
      }
      notify();
      return api;
    },
    clear() {
      api.anchor = null;
      if (set.size === 0) return api;
      set.clear();
      notify();
      return api;
    },
    /** True when the limit of MAX_SELECTION ids is reached. */
    get full() {
      return set.size >= MAX_SELECTION;
    },
    /** Runs fn with notifications coalesced into one. */
    batch(fn) {
      batching += 1;
      try {
        fn();
      } finally {
        batching -= 1;
        if (batching === 0 && dirty) {
          dirty = false;
          emit();
        }
      }
    },
    /** Subscribes to changes; returns the unsubscribe function. */
    subscribe(fn) {
      subs.add(fn);
      return () => subs.delete(fn);
    },
  };

  function notify() {
    if (batching > 0) {
      dirty = true;
      return;
    }
    emit();
  }

  function emit() {
    for (const fn of Array.from(subs)) {
      try {
        fn(api);
      } catch (e) {
        console.error('selection subscriber failed', e);
      }
    }
  }

  return api;
}

function asList(ids) {
  if (ids === null || ids === undefined) return [];
  if (typeof ids === 'number') return [ids];
  return ids;
}
