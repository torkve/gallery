// The tag tree, cached for the page, plus Unicode-aware matching for typeaheads.
//
//   const tree = await loadTags(api);          // { list, byId, children(id|null), roots, ancestors(id), descendants(id) }
//   invalidateTags();                          // after any tag mutation (also emits tags:changed)
//   matchTags(tree, 'дач', 10)                 // best matches for a typeahead
//
// GET /tags returns the whole tree as one page (parents before children).

import { api as unboundApi } from '../../core/api.js';
import { getLang } from '../../core/i18n.js';
import { bus } from '../../core/store.js';

let cache = null; // Promise<tree>
let cacheAt = 0;
const MAX_AGE_MS = 60_000;

/**
 * Folds a string for matching: case-insensitive (locale-independent), Unicode
 * normalised, diacritics removed (é → e, ё → е) except the breve of й, which is a
 * letter of its own in Russian.
 */
export function foldKey(s) {
  return String(s ?? '')
    .toLowerCase()
    .normalize('NFD')
    .replace(/(?<![иИ])\p{M}/gu, '')
    .normalize('NFC')
    .trim();
}

function collator() {
  return new Intl.Collator(getLang(), { sensitivity: 'base', numeric: true });
}

function build(list) {
  const byId = new Map(list.map((t) => [t.id, t]));
  const kids = new Map();
  const cmp = collator();
  for (const t of list) {
    const p = t.parent_id && byId.has(t.parent_id) ? t.parent_id : null;
    if (!kids.has(p)) kids.set(p, []);
    kids.get(p).push(t);
  }
  for (const arr of kids.values()) arr.sort((a, b) => cmp.compare(a.name, b.name));
  const keyed = list.map((t) => ({ tag: t, name: foldKey(t.name), path: foldKey(t.path) }));
  return {
    list,
    byId,
    keyed,
    get roots() {
      return kids.get(null) ?? [];
    },
    children(id) {
      return kids.get(id ?? null) ?? [];
    },
    /** Ancestors of a tag, root first. */
    ancestors(id) {
      const out = [];
      let cur = byId.get(id);
      const seen = new Set();
      while (cur && cur.parent_id && byId.has(cur.parent_id) && !seen.has(cur.parent_id)) {
        seen.add(cur.parent_id);
        cur = byId.get(cur.parent_id);
        out.unshift(cur);
      }
      return out;
    },
    /** All descendants (depth-first). */
    descendants(id) {
      const out = [];
      const stack = [...(kids.get(id) ?? [])].reverse();
      while (stack.length) {
        const t = stack.pop();
        out.push(t);
        stack.push(...[...(kids.get(t.id) ?? [])].reverse());
      }
      return out;
    },
    /** Whether `id` is `ancestorId` or below it. */
    isWithin(id, ancestorId) {
      let cur = byId.get(id);
      const seen = new Set();
      while (cur && !seen.has(cur.id)) {
        if (cur.id === ancestorId) return true;
        seen.add(cur.id);
        cur = cur.parent_id ? byId.get(cur.parent_id) : null;
      }
      return false;
    },
    /** The tag whose path equals `path` (folded), or null. */
    byPath(path) {
      const k = foldKey(path);
      return keyed.find((x) => x.path === k)?.tag ?? null;
    },
  };
}

/** Loads (or returns the cached) tag tree. */
export function loadTags(api, { fresh = false } = {}) {
  if (!cache || fresh || Date.now() - cacheAt > MAX_AGE_MS) {
    cacheAt = Date.now();
    const p = (async () => {
      const list = [];
      // The cache is shared by views and dialogs: load it with the unbound client,
      // so leaving the view that happened to start it does not abort the others.
      for await (const items of unboundApi.pages('/tags')) list.push(...items);
      return build(list);
    })();
    cache = p;
    // A failed (or aborted) load must not stay cached.
    p.catch(() => {
      if (cache === p) cache = null;
    });
  }
  return cache;
}

/** Drops the cache and tells open views (`tags:changed`). */
export function invalidateTags(detail = {}) {
  cache = null;
  bus.emit('tags:changed', detail);
}

/**
 * The best `limit` tags for a typed query: name prefix first, then a word of the
 * name/path starting with it, then substring matches; ties by shorter path.
 */
export function matchTags(tree, query, limit = 10, { exclude } = {}) {
  const q = foldKey(query);
  if (!q) return [];
  const scored = [];
  for (const k of tree.keyed) {
    if (exclude?.has(k.tag.id)) continue;
    let score = -1;
    if (k.name === q) score = 0;
    else if (k.name.startsWith(q)) score = 1;
    else if (k.path === q) score = 0;
    else if (k.path.startsWith(q)) score = 2;
    else if (k.name.split(/[\s/_\-.,()]+/u).some((w) => w.startsWith(q))) score = 3;
    else if (k.path.split(/[\s/_\-.,()]+/u).some((w) => w.startsWith(q))) score = 4;
    else if (k.path.includes(q)) score = 5;
    if (score >= 0) scored.push([score, k.tag]);
  }
  const cmp = collator();
  scored.sort((a, b) => a[0] - b[0] || a[1].path.length - b[1].path.length || cmp.compare(a[1].path, b[1].path));
  return scored.slice(0, limit).map((x) => x[1]);
}

/** Splits a typed path ("Albums / Дача") into clean segments. */
export function pathSegments(text) {
  return String(text ?? '').split('/').map((s) => s.trim()).filter(Boolean);
}
