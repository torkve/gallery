// A tiny reactive store and an event bus.
//
//   const counter = createStore({ n: 0 });
//   const off = counter.subscribe((state, prev) => render(state.n));
//   counter.set({ n: counter.get().n + 1 });      // shallow merge
//   counter.set((s) => ({ n: s.n + 1 }));         // or an updater
//   off();                                        // (or ctx.scope.add(off))
//
//   bus.on('media:changed', (detail) => …);       // returns the unsubscribe function
//   bus.emit('media:changed', { ids: [1, 2] });
//
// Stores hold plain data. Subscribers run synchronously after each set() that
// changed at least one top-level key (compared with Object.is).

/**
 * @template T
 * @param {T} initial
 */
export function createStore(initial) {
  let state = Object.freeze({ ...initial });
  const subs = new Set();

  return {
    /** @returns {T} the current (frozen) state */
    get() {
      return state;
    },
    /** Shallow-merges a patch (or the result of an updater function). */
    set(patch) {
      const next = typeof patch === 'function' ? patch(state) : patch;
      if (!next) return;
      let changed = false;
      for (const k of Object.keys(next)) {
        if (!Object.is(state[k], next[k])) {
          changed = true;
          break;
        }
      }
      if (!changed) return;
      const prev = state;
      state = Object.freeze({ ...state, ...next });
      for (const fn of Array.from(subs)) {
        try {
          fn(state, prev);
        } catch (e) {
          console.error('store subscriber failed', e);
        }
      }
    },
    /**
     * Subscribes; returns the unsubscribe function. With `{ immediate: true }` the
     * subscriber also runs once right away.
     */
    subscribe(fn, { immediate = false } = {}) {
      subs.add(fn);
      if (immediate) fn(state, state);
      return () => subs.delete(fn);
    },
    /** Runs fn(value) whenever selector(state) changes (Object.is); returns unsubscribe. */
    select(selector, fn, { immediate = false } = {}) {
      let last = selector(state);
      if (immediate) fn(last);
      const sub = (s) => {
        const v = selector(s);
        if (!Object.is(v, last)) {
          last = v;
          fn(v);
        }
      };
      subs.add(sub);
      return () => subs.delete(sub);
    },
  };
}

/** Creates an event bus. */
export function createBus() {
  const handlers = new Map();
  return {
    /** Subscribes to `type`; returns the unsubscribe function. */
    on(type, fn) {
      if (!handlers.has(type)) handlers.set(type, new Set());
      handlers.get(type).add(fn);
      return () => handlers.get(type)?.delete(fn);
    },
    /** Subscribes for one event. */
    once(type, fn) {
      const off = this.on(type, (d) => {
        off();
        fn(d);
      });
      return off;
    },
    /** Calls every handler of `type` with `detail`. */
    emit(type, detail) {
      for (const fn of Array.from(handlers.get(type) ?? [])) {
        try {
          fn(detail);
        } catch (e) {
          console.error(`bus handler for ${type} failed`, e);
        }
      }
    },
  };
}

/**
 * The application-wide bus. Event names are `<area>:<what>`; documented ones:
 * - `auth:changed`     { user }   the logged-in user changed (login, logout, re-auth as another user)
 * - `route:changed`    { route }  after a view was rendered
 * - `lang:changed`     { lang }
 * - `media:changed`    { ids }    media items were modified (views refresh what they show)
 * - `upload:progress`  {…}        owned by the upload view
 */
export const bus = createBus();
