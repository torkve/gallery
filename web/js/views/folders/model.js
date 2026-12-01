// The folder tree of the library roots (GET /media/folders): the flat list of
// { root, path, count, total } nested by path prefix, per root, plus labels and the
// URL of a folder. Used by the Folders view and the saved-search builder.

import { t } from '../../core/i18n.js';
import './strings.js';

/** Every folder entry of the library (the response is one unpaged list). */
export async function loadFolders(api, opts = {}) {
  const res = await api.get('/media/folders', opts);
  return Array.isArray(res?.folders) ? res.folders : [];
}

/** A relative folder path as the API accepts it ('' = the root itself). */
export function validPath(path) {
  return typeof path === 'string' && !path.startsWith('/') && !path.endsWith('/') && !path.includes('//');
}

/** The last segment of a path ('' for the root). */
export function folderName(path) {
  return path.slice(path.lastIndexOf('/') + 1);
}

/** The parent path of a non-empty path ('' for a top-level folder). */
export function parentPath(path) {
  const i = path.lastIndexOf('/');
  return i < 0 ? '' : path.slice(0, i);
}

const keyOf = (root, path) => `${root}\u0000${path}`;

/**
 * Nests the flat entries: [{ root, path, name, count, total, children: [...] }] —
 * one node per root (path ''), children sorted by name. Missing ancestors (the
 * server sends them, but be lenient) are made up with zero counts.
 */
export function buildTree(entries) {
  const nodes = new Map();
  const roots = [];
  const node = (root, path) => {
    const k = keyOf(root, path);
    let n = nodes.get(k);
    if (n) return n;
    n = { root, path, name: folderName(path), count: 0, total: 0, children: [] };
    nodes.set(k, n);
    if (path === '') roots.push(n);
    else node(root, parentPath(path)).children.push(n);
    return n;
  };
  for (const e of entries) {
    if (!Number.isInteger(e?.root) || !validPath(e.path)) continue;
    const n = node(e.root, e.path);
    n.count = Number(e.count) || 0;
    n.total = Number(e.total) || 0;
  }
  const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });
  const sort = (list) => {
    list.sort((a, b) => collator.compare(a.name, b.name) || (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
    for (const n of list) sort(n.children);
  };
  roots.sort((a, b) => a.root - b.root);
  for (const r of roots) sort(r.children);
  return { roots, find: (root, path) => nodes.get(keyOf(root, path)) ?? null };
}

/** "Library folder 2" — roots are known by id only (absolute paths are never sent). */
export function rootLabel(root) {
  return t('folders.root', { id: root });
}

/** A folder for humans: "2024/05", the root's own label for '', prefixed by the root when there are several. */
export function folderLabel(root, path, { multiRoot = true } = {}) {
  if (path === '') return rootLabel(root);
  return multiRoot ? `${rootLabel(root)} / ${path}` : path;
}

/** The Folders view URL of a folder. */
export function folderHref(root, path, subfolders = false) {
  const q = new URLSearchParams({ root: String(root), path });
  if (subfolders) q.set('sub', '1');
  return `/folders?${q}`;
}
