// The listing model behind media grids (see js/media/README.txt).
//
// `sort=taken` (the default) is *segmented*: `/media/buckets?by=day` gives the exact
// number of items per capture day, so the whole timeline — its scroll height, the
// month scrubber, jumping to any date — is known before any item is loaded. Days
// are grouped into segments of at most CHUNK items that never cross a month. A
// segment owns a range of local capture days and loads its items on demand with
// `/media?local_from=&local_to=` (the same local calendar days the buckets count,
// so every item lands in exactly one segment) and can be evicted again; memory
// stays bounded at any library size.
//
// Items without capture time (the `null` bucket) form the "No date" segment, loaded
// with `/media?undated=true`.
//
// Other sorts are *linear*: one keyset page per segment, the next segment created
// when a page reports `next`. Evicted pages keep their cursor and are re-fetched.

import { isAbort } from '../core/api.js';
import { hasRole } from '../core/session.js';

export const CHUNK = 1000;
export const PAGE = 500;

const FILTER_KEYS = ['event', 'tag', 'person', 'rating_min', 'flagged', 'kind', 'from', 'to', 'local_from', 'local_to', 'bbox', 'place', 'q', 'search', 'trash', 'hidden', 'roll', 'origin', 'origin_device', 'undated', 'offline', 'folder_root', 'folder', 'subfolders', 'query'];

/** The `/media` filters of a query object (no sort/cursor/limit). `hidden` is
 * dropped for non-administrators: the server refuses it to them. */
export function filtersOf(query) {
  const out = {};
  for (const k of FILTER_KEYS) {
    if (k === 'hidden' && !hasRole('admin')) continue;
    const v = query?.[k];
    if (v !== undefined && v !== null && v !== '') out[k] = v;
  }
  return out;
}

/** Local calendar day ("YYYY-MM-DD") of an item, or null when undated. */
export function dayOf(item) {
  const local = item?.taken_at?.local;
  return typeof local === 'string' && local.length >= 10 ? local.slice(0, 10) : null;
}

/**
 * @param {object} api       client (ctx.api or api.with(signal))
 * @param {object} query     MediaListQuery filters + sort/order
 * @param {{ chunk?: number, page?: number, itemFilter?: (item) => boolean }} [opts]
 */
export function createMediaSource(api, query = {}, opts = {}) {
  const sort = query.sort || 'taken';
  const order = query.order || (sort === 'taken' || sort === 'imported' ? 'desc' : 'asc');
  const filters = filtersOf(query);
  const chunk = opts.chunk ?? CHUNK;
  const page = opts.page ?? PAGE;
  const segmented = sort === 'taken' && opts.segmented !== false;
  // Optional client-side post-filter (counts from the buckets then over-estimate
  // until segments load).
  const itemFilter = typeof opts.itemFilter === 'function' ? opts.itemFilter : null;
  const subs = new Set();
  const where = new Map(); // id → segment
  let segments = [];
  let generation = 0;
  let destroyed = false;
  let months = []; // [{ key: 'YYYY-MM', count, first: segIndex }]

  function emit(ev) {
    for (const fn of Array.from(subs)) {
      try {
        fn(ev);
      } catch (e) {
        console.error('media source subscriber failed', e);
      }
    }
  }

  function makeSegment(props) {
    return { state: 'idle', items: null, error: null, promise: null, controller: null, loadedAt: 0, ...props };
  }

  function buildSegmented(buckets) {
    const dated = buckets.filter((b) => b.key);
    const undated = buckets.find((b) => !b.key);
    // Newest first from the server; asc order reverses the dated part.
    dated.sort((a, b) => (a.key < b.key ? 1 : a.key > b.key ? -1 : 0));
    if (order === 'asc') dated.reverse();
    const out = [];
    let cur = null;
    const flush = () => {
      if (cur) out.push(cur);
      cur = null;
    };
    for (const b of dated) {
      const month = b.key.slice(0, 7);
      if (!cur || cur.month !== month || (cur.count + b.count > chunk && cur.count > 0)) {
        flush();
        cur = makeSegment({ month, days: [], count: 0 });
      }
      cur.days.push({ key: b.key, count: b.count });
      cur.count += b.count;
    }
    flush();
    // Time ranges: each segment spans its days; neighbours touch, the ends are open.
    for (let i = 0; i < out.length; i++) {
      const s = out[i];
      const days = s.days.map((d) => d.key).sort();
      s.firstDay = days[0];
      s.lastDay = days[days.length - 1];
      s.key = `${s.firstDay}_${s.lastDay}`;
    }
    // Ownership by *local* capture day (what the buckets count): a segment owns the
    // days from its first day up to the first day of its newer neighbour; the oldest
    // and newest segments are open-ended. `/media?local_from=&local_to=` selects by
    // the same local days, so every item lands in exactly one segment.
    for (let i = 0; i < out.length; i++) {
      const s = out[i];
      const newer = order === 'desc' ? out[i - 1] : out[i + 1];
      const older = order === 'desc' ? out[i + 1] : out[i - 1];
      s.dayLo = older ? s.firstDay : null;
      s.dayHi = newer ? newer.firstDay : null; // exclusive
    }
    // The user's own from/to filters still apply (ANDed by the server).
    if (undated && undated.count > 0) {
      out.push(makeSegment({ key: 'undated', month: null, days: [{ key: null, count: undated.count }], count: undated.count, undated: true }));
    }
    out.forEach((s, i) => {
      s.index = i;
    });
    const ms = [];
    for (const s of out) {
      const last = ms[ms.length - 1];
      if (last && last.key === s.month) last.count += s.count;
      else ms.push({ key: s.month, count: s.count, first: s.index });
    }
    months = ms;
    return out;
  }

  function rangeQuery(s) {
    const q = { ...filters, sort, order, limit: page };
    if (s.undated) {
      q.undated = true;
      return q;
    }
    // Dated segments only: an open-ended segment must not pick up undated items.
    q.undated = false;
    // The segment's days, intersected with the listing's own local_from/local_to.
    if (s.dayLo && !(q.local_from && q.local_from > s.dayLo)) q.local_from = s.dayLo;
    if (s.dayHi && !(q.local_to && q.local_to < s.dayHi)) q.local_to = s.dayHi;
    return q;
  }

  async function fetchSegment(s, signal) {
    if (!segmented) {
      const res = await api.get('/media', { query: { ...filters, sort, order, limit: page, cursor: s.cursor ?? undefined }, signal });
      return { items: res.items ?? [], next: res.next ?? null };
    }
    const items = [];
    let cursor;
    const q = rangeQuery(s);
    for (;;) {
      const res = await api.get('/media', { query: { ...q, cursor }, signal });
      const batch = res.items ?? [];
      if (s.undated) {
        for (const it of batch) if (!it.taken_at) items.push(it);
      } else {
        for (const it of batch) if (owns(s, it)) items.push(it);
      }
      if (!res.next) break;
      cursor = res.next;
    }
    if (!s.undated) {
      // Listing order is by UTC instant; mixed UTC offsets can interleave local days.
      // Keep each local day contiguous (stable, in the listing direction).
      const dir = order === 'desc' ? -1 : 1;
      items.sort((a, b) => {
        const da = dayOf(a);
        const db = dayOf(b);
        return da === db ? 0 : da < db ? -dir : dir;
      });
    }
    return { items, next: null };
  }

  /** Whether the item's local capture day belongs to segment s. */
  function owns(s, it) {
    const day = dayOf(it);
    if (day === null) return false;
    return (s.dayLo === null || day >= s.dayLo) && (s.dayHi === null || day < s.dayHi);
  }

  function indexItems(s) {
    for (const it of s.items) where.set(it.id, s);
  }
  function unindexItems(s) {
    if (!s.items) return;
    for (const it of s.items) if (where.get(it.id) === s) where.delete(it.id);
  }

  /**
   * Loads a segment. `force` re-reads a loaded one in the background: its old items
   * stay visible until the new ones arrive (stale-while-revalidate).
   */
  function load(s, { force = false } = {}) {
    if (destroyed) return Promise.resolve(s);
    if (s.state === 'loaded' && !force) return Promise.resolve(s);
    if (s.promise && force && s.state === 'loaded') {
      // A newer change: restart the revalidation instead of reusing older data.
      s.controller?.abort();
      s.promise = null;
    }
    if (s.promise) return s.promise;
    const gen = generation;
    const controller = new AbortController();
    const parent = api.signal;
    const onAbort = () => controller.abort();
    parent?.addEventListener('abort', onAbort, { once: true });
    s.controller = controller;
    const revalidate = s.state === 'loaded';
    if (revalidate) s.staleTry = performance.now();
    if (!revalidate) {
      s.state = 'loading';
      s.error = null;
      emit({ type: 'segment', segment: s, state: 'loading' });
    }
    const p = fetchSegment(s, controller.signal)
      .then(({ items, next }) => {
        if (gen !== generation || destroyed) return s;
        if (revalidate) unindexItems(s);
        s.stale = false;
        s.items = itemFilter ? items.filter(itemFilter) : items;
        if (itemFilter && segmented) s.count = s.items.length;
        s.state = 'loaded';
        s.loadedAt = performance.now();
        indexItems(s);
        if (!segmented) {
          s.count = s.items.length;
          s.next = next;
          if (next && s.index === segments.length - 1) {
            segments.push(makeSegment({ key: `p${segments.length}`, cursor: next, count: page, index: segments.length, estimated: true }));
          }
        }
        emit({ type: 'segment', segment: s, state: 'loaded' });
        return s;
      })
      .catch((e) => {
        if (revalidate) {
          // Keep the stale items; the grid retries stale segments in view.
          s.stale = true;
          s.staleTry = performance.now();
          return s;
        }
        if (gen !== generation) {
          if (s.state === 'loading') s.state = 'idle';
          return s;
        }
        s.state = isAbort(e) ? 'idle' : 'error';
        s.error = isAbort(e) ? null : e;
        if (!isAbort(e)) emit({ type: 'segment', segment: s, state: 'error', error: e });
        return s;
      })
      .finally(() => {
        parent?.removeEventListener('abort', onAbort);
        // A restarted revalidation owns the fields now.
        if (s.promise === p) {
          s.promise = null;
          s.controller = null;
        }
      });
    s.promise = p;
    return p;
  }

  function evict(s) {
    if (s.state === 'loading') {
      s.controller?.abort();
      return;
    }
    // A revalidation in flight must not repopulate an evicted segment.
    if (s.promise) s.controller?.abort();
    if (s.state !== 'loaded') return;
    unindexItems(s);
    s.items = null;
    s.state = 'idle';
    emit({ type: 'segment', segment: s, state: 'evicted' });
  }

  const source = {
    sort,
    order,
    filters,
    query: { ...filters, sort, order },
    segmented,
    get segments() {
      return segments;
    },
    /** Months of the timeline (segmented mode): [{ key: 'YYYY-MM'|null, count, first }]. */
    get months() {
      return months;
    },
    /** Expected number of items (exact in segmented mode, a lower bound otherwise). */
    get total() {
      let n = 0;
      for (const s of segments) n += s.count;
      return n;
    },
    /** True when `total` is exact (segmented without a client-side post-filter, or fully loaded). */
    get complete() {
      if (itemFilter) return segments.every((s) => s.state === 'loaded') && (segmented || !segments[segments.length - 1]?.next);
      return segmented || (segments.length > 0 && segments[segments.length - 1].state === 'loaded' && !segments[segments.length - 1].next);
    },
    /** Loads the segment list (buckets); call once, and again to refresh. */
    async init() {
      // Fetch first: a failed refresh leaves the current state untouched.
      let next;
      if (segmented) {
        const res = await api.get('/media/buckets', { query: { ...filters, by: 'day' } });
        if (destroyed) return source;
        next = buildSegmented(res.buckets ?? []);
      } else {
        next = [makeSegment({ key: 'p0', cursor: null, count: page, index: 0, estimated: true })];
        months = [];
      }
      generation += 1;
      // Loaded segments that still exist keep their items (marked stale) so a refresh
      // does not blank the grid; the caller re-reads them with load(s, { force }).
      const old = new Map();
      for (const s of segments) {
        s.controller?.abort();
        if (s.state === 'loaded' && segmented) old.set(s.key, s);
      }
      where.clear();
      for (const s of next) {
        const o = old.get(s.key);
        if (!o) continue;
        s.items = o.items;
        s.state = 'loaded';
        s.stale = true;
        s.pinned = o.pinned;
        s.version = (o.version ?? 0) + 1;
        indexItems(s);
      }
      segments = next;
      emit({ type: 'reset' });
      return source;
    },
    load,
    evict,
    /** Total number of items currently held in memory. */
    loadedCount() {
      let n = 0;
      for (const s of segments) if (s.items) n += s.items.length;
      return n;
    },
    /** The segment owning a local capture day ("YYYY-MM-DD"; null = undated). */
    segmentForDay(day) {
      if (!segmented) return null;
      if (day === null) return segments.find((x) => x.undated) ?? null;
      return segments.find((x) => !x.undated && (x.dayLo === null || day >= x.dayLo) && (x.dayHi === null || day < x.dayHi)) ?? null;
    },
    /** Segment holding item `id` (loaded segments only) or null. */
    segmentOf(id) {
      return where.get(id) ?? null;
    },
    /** { segment, index, item } of a loaded item id, or null. */
    locate(id) {
      const s = where.get(id);
      if (!s || !s.items) return null;
      const index = s.items.findIndex((it) => it.id === id);
      return index < 0 ? null : { segment: s, index, item: s.items[index] };
    },
    item(id) {
      return source.locate(id)?.item ?? null;
    },
    /** Replaces the summary of a loaded item (fields of a MediaDetail are picked). */
    patchItem(id, patch) {
      const loc = source.locate(id);
      if (!loc) return null;
      const old = loc.item;
      const next = { ...old };
      for (const k of Object.keys(old)) if (k in patch) next[k] = patch[k];
      loc.segment.items[loc.index] = next;
      const geometry = old.width !== next.width || old.height !== next.height;
      emit({ type: 'items', segment: loc.segment, ids: [id], geometry });
      return next;
    },
    /** Removes loaded items (they left the listing). */
    removeItems(ids) {
      const set = new Set(ids);
      const touched = new Set();
      for (const id of set) {
        const s = where.get(id);
        if (s) touched.add(s);
        where.delete(id);
      }
      for (const s of touched) {
        const before = s.items.length;
        s.items = s.items.filter((it) => !set.has(it.id));
        s.count = Math.max(0, s.count - (before - s.items.length));
        emit({ type: 'segment', segment: s, state: 'loaded' });
      }
      return touched.size;
    },
    /** Whether a summary still belongs to this listing (filters the client can check). */
    matches(item) {
      if (!item) return false;
      if (itemFilter && !itemFilter(item)) return false;
      if (filters.trash === true || filters.trash === 'true') {
        if (!item.trashed_at) return false;
      } else if (item.trashed_at) {
        return false;
      }
      const hidden = String(filters.hidden ?? 'false');
      if (hidden === 'only' ? !item.hidden : item.hidden && hidden !== 'true') return false;
      if (filters.undated !== undefined && String(!item.taken_at) !== String(filters.undated)) return false;
      if (filters.local_from !== undefined || filters.local_to !== undefined) {
        const day = dayOf(item);
        if (day === null || (filters.local_from && day < filters.local_from) || (filters.local_to && day >= filters.local_to)) return false;
      }
      if (filters.flagged !== undefined && String(item.flagged) !== String(filters.flagged)) return false;
      if (filters.offline !== undefined && String(!!item.offline) !== String(filters.offline)) return false;
      if (filters.rating_min !== undefined && item.rating < Number(filters.rating_min)) return false;
      if (filters.kind === 'video' && item.kind !== 'video') return false;
      if (filters.kind === 'photo' && item.kind !== 'photo') return false;
      if (filters.kind === 'raw' && item.format !== 'raw') return false;
      if (filters.event !== undefined && String(item.event_id) !== String(filters.event)) return false;
      return true;
    },
    /** True when some filters cannot be checked client-side (tag, person, q, …). */
    get opaqueFilters() {
      return ['tag', 'person', 'bbox', 'place', 'q', 'search', 'roll', 'origin', 'origin_device', 'from', 'to', 'folder_root', 'query'].some((k) => k in filters);
    },
    /**
     * Loads every item id of the listing (for "select all"), up to `max`.
     * Uses loaded segments as they are and plain keyset paging otherwise.
     */
    async allIds(max, signal) {
      const ids = [];
      let cursor;
      for (;;) {
        const res = await api.get('/media', { query: { ...filters, sort, order, limit: PAGE, cursor }, signal });
        const batch = (res.items ?? []).filter((it) => !itemFilter || itemFilter(it));
        for (let i = 0; i < batch.length; i++) {
          ids.push(batch[i].id);
          if (ids.length >= max) return { ids, truncated: !!res.next || i < batch.length - 1 };
        }
        if (!res.next) return { ids, truncated: false };
        cursor = res.next;
      }
    },
    subscribe(fn) {
      subs.add(fn);
      return () => subs.delete(fn);
    },
    destroy() {
      destroyed = true;
      generation += 1;
      for (const s of segments) s.controller?.abort();
      subs.clear();
      where.clear();
    },
  };
  return source;
}
