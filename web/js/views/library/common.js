// Shared frame of the library grid views (timeline, flagged, last import, trash,
// hidden): heading, optional toolbar, the media grid, and the router hooks.

import { h } from '../../core/dom.js';
import { formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { createMediaGrid } from '../../media/grid.js';
import './strings.js';

/**
 * @param {object} ctx view context
 * @param {object} o
 * @param {string} o.title            heading text
 * @param {string} o.viewClass        e.g. 'view-timeline'
 * @param {object} o.query            /media filters
 * @param {Node[]} [o.tools]          controls next to the heading
 * @param {Node}   [o.intro]          element under the heading
 * @param {object} [o.grid]           extra createMediaGrid options
 * @param {(ctx) => boolean} [o.update] handles query changes the grid does not
 */
export async function libraryView(ctx, o) {
  const grid = createMediaGrid(ctx, { query: o.query, ...o.grid });
  const count = h('span', { class: 'muted library-count', dataset: { testid: 'library-count' } });
  const header = h('div', { class: 'view-header' },
    h('h1', null, o.title),
    count,
    o.tools?.length ? h('div', { class: 'actions library-tools' }, o.tools) : null);
  const el = h('section', { class: ['view', 'view-wide', 'view-library', o.viewClass] }, header, o.intro ?? null, grid.el);
  const showCount = () => {
    const n = grid.source.total;
    count.textContent = grid.source.complete ? t('library.items', { count: n, n: formatNumber(n) }) : '';
  };
  ctx.scope.add(grid.source.subscribe(showCount));
  // Wait for the first screen so the router's scroll restoration lands on content
  // (bounded: a slow server must not block the view).
  await Promise.race([grid.ready, new Promise((r) => setTimeout(r, 1500))]);
  showCount();
  return {
    el,
    destroy: () => grid.destroy(),
    update: (next) => grid.update(next) || (o.update ? o.update(next) : false),
    grid,
  };
}

/** A <select> bound to a query parameter; changing it navigates. */
export function querySelect(ctx, { name, label, options, value, onChange }) {
  const sel = h('select', { name, 'aria-label': label, title: label, dataset: { testid: `filter-${name}` } },
    options.map((op) => h('option', { value: op.value, selected: String(op.value) === String(value) }, op.label)));
  sel.addEventListener('change', () => (onChange ? onChange(sel.value) : setParam(ctx, name, sel.value)));
  return sel;
}

/** Navigates to the current path with one query parameter changed ('' removes it). */
export function setParam(ctx, name, value) {
  const u = new URL(location.href);
  if (value === '' || value === null || value === undefined) u.searchParams.delete(name);
  else u.searchParams.set(name, String(value));
  u.searchParams.delete('view');
  ctx.navigate(u.pathname + u.search);
}
