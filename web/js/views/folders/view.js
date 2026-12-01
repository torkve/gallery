// Folders (/folders?root=&path=&sub=1): the directory tree of the library roots
// (GET /media/folders) beside a media grid of the chosen folder
// (/media?folder_root=&folder=, `subfolders=true` with "Include subfolders").
// The selection lives in the URL; a change re-renders the view.

import { h } from '../../core/dom.js';
import { formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { createMediaGrid } from '../../media/grid.js';
import { buildTree, folderHref, loadFolders, parentPath, rootLabel, validPath } from './model.js';
import '../library/strings.js';
import './strings.js';

const EXPANDED_KEY = 'gallery.folders.expanded';

function loadExpanded() {
  try {
    const v = JSON.parse(localStorage.getItem(EXPANDED_KEY) ?? 'null');
    return Array.isArray(v) ? new Set(v.filter((x) => typeof x === 'string')) : null;
  } catch {
    return null;
  }
}

function saveExpanded(set) {
  try {
    localStorage.setItem(EXPANDED_KEY, JSON.stringify([...set].slice(0, 2000)));
  } catch {
    // storage unavailable
  }
}

/** The selected folder from the URL, or null. */
function selectedFolder(q) {
  const root = q.get('root');
  const path = q.get('path') ?? '';
  if (!root || !/^\d+$/.test(root) || Number(root) < 1 || !validPath(path)) return null;
  return { root: Number(root), path, sub: q.get('sub') === '1' };
}

export default async function FoldersView(ctx) {
  const sel = selectedFolder(ctx.query);
  const tree = buildTree(await loadFolders(ctx.api));
  const multiRoot = tree.roots.length > 1;
  const key = (n) => `${n.root}:${n.path}`;
  const stored = loadExpanded();
  // First visit: the roots are open.
  const expanded = stored ?? new Set(tree.roots.map(key));
  if (sel) {
    // The chosen folder's ancestors are open.
    for (let p = sel.path; p !== ''; p = parentPath(p)) expanded.add(`${sel.root}:${parentPath(p)}`);
  }

  function nodeEl(n) {
    const isSel = !!sel && sel.root === n.root && sel.path === n.path;
    const open = expanded.has(key(n));
    const kids = n.children.length
      ? h('ul', { class: 'folder-children list-plain', role: 'group', hidden: !open }, n.children.map((c) => nodeEl(c)))
      : null;
    const toggle = n.children.length
      ? h('button', {
        type: 'button',
        class: 'icon-button folder-toggle',
        'aria-expanded': String(open),
        'aria-label': t(open ? 'folders.collapse' : 'folders.expand', { name: n.path === '' ? rootLabel(n.root) : n.name }),
        on: {
          click: (e) => {
            const btn = e.currentTarget;
            const now = btn.getAttribute('aria-expanded') !== 'true';
            btn.setAttribute('aria-expanded', String(now));
            btn.setAttribute('aria-label', t(now ? 'folders.collapse' : 'folders.expand', { name: n.path === '' ? rootLabel(n.root) : n.name }));
            btn.replaceChildren(icon(now ? 'chevronDown' : 'chevronRight'));
            kids.hidden = !now;
            if (now) expanded.add(key(n));
            else expanded.delete(key(n));
            saveExpanded(expanded);
          },
        },
      }, icon(open ? 'chevronDown' : 'chevronRight'))
      : h('span', { class: 'folder-toggle-space', 'aria-hidden': 'true' });
    const label = n.path === '' ? rootLabel(n.root) : n.name;
    return h('li', { class: 'folder-node', dataset: { root: n.root, path: n.path } },
      h('div', { class: ['folder-row', isSel && 'selected'] },
        toggle,
        h('a', {
          class: 'folder-link',
          href: folderHref(n.root, n.path, sel?.sub),
          'aria-current': isSel ? 'page' : undefined,
          title: n.path === '' ? label : `${multiRoot ? `${rootLabel(n.root)} / ` : ''}${n.path}`,
        }, icon('folder'), h('span', { class: 'folder-name' }, label)),
        h('span', { class: 'muted small folder-count', title: t('folders.counts', { count: n.count, total: n.total }) }, formatNumber(n.total))),
      kids);
  }

  const treeEl = h('nav', { class: 'folders-tree card', 'aria-label': t('folders.treeLabel'), dataset: { testid: 'folders-tree' } },
    tree.roots.length
      ? h('ul', { class: 'list-plain folder-roots' }, tree.roots.map((r) => nodeEl(r)))
      : h('p', { class: 'muted' }, t('folders.none')));

  const count = h('span', { class: 'muted library-count', dataset: { testid: 'library-count' } });
  let grid = null;
  let main;
  if (sel) {
    const node = tree.find(sel.root, sel.path);
    const crumbs = [h('li', null, h('a', { href: folderHref(sel.root, '', sel.sub) }, rootLabel(sel.root)))];
    let acc = '';
    for (const seg of sel.path ? sel.path.split('/') : []) {
      acc = acc ? `${acc}/${seg}` : seg;
      crumbs.push(h('li', null, h('a', { href: folderHref(sel.root, acc, sel.sub), 'aria-current': acc === sel.path ? 'page' : undefined }, seg)));
    }
    const sub = h('label', { class: 'field-inline folders-sub' },
      h('input', {
        type: 'checkbox',
        checked: sel.sub,
        dataset: { testid: 'folders-subfolders' },
        on: { change: (e) => ctx.navigate(folderHref(sel.root, sel.path, e.currentTarget.checked)) },
      }),
      h('span', null, t('folders.subfolders')));
    grid = createMediaGrid(ctx, {
      query: { folder_root: sel.root, folder: sel.path || undefined, subfolders: sel.sub || undefined },
      group: 'day',
      scrubber: false,
      empty: node && !sel.sub && node.count === 0 && node.total > 0 ? t('folders.emptyHasSub') : t('folders.empty'),
    });
    const showCount = () => {
      const n = grid.source.total;
      count.textContent = grid.source.complete ? t('library.items', { count: n, n: formatNumber(n) }) : '';
    };
    ctx.scope.add(grid.source.subscribe(showCount));
    main = h('div', { class: 'folders-main' },
      h('div', { class: 'row-between folders-bar' },
        h('nav', { 'aria-label': t('folders.breadcrumb') }, h('ol', { class: 'folders-crumbs list-plain', dataset: { testid: 'folders-crumbs' } }, crumbs)),
        sub),
      grid.el);
    await Promise.race([grid.ready, new Promise((r) => setTimeout(r, 1500))]);
    showCount();
  } else {
    main = h('div', { class: 'folders-main' }, h('p', { class: 'muted folders-hint' }, tree.roots.length ? t('folders.choose') : ''));
  }

  const el = h('section', { class: 'view view-wide view-folders' },
    h('div', { class: 'view-header' }, h('h1', null, t('nav.folders')), count),
    h('div', { class: 'folders-layout' }, treeEl, main));
  return {
    el,
    destroy: () => grid?.destroy(),
    update: (next) => (grid ? grid.update(next) : false),
  };
}
