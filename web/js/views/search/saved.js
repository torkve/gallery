// One saved search: its summary, edit / rename / delete, and its results in the
// shared grid (GET /media?search=<id>).

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { hasRole } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { menuButton } from '../../core/ui/menu.js';
import { toastError } from '../../core/ui/toast.js';
import { createMediaGrid } from '../../media/grid.js';
import '../organize/bulk.js';
import { deleteSearch, renameSearch } from './actions.js';
import { describe } from './describe.js';
import './strings.js';

export default async function SavedSearchView(ctx) {
  const id = Number(ctx.params.id);
  let sv = await ctx.api.get(`/searches/${id}`);
  const editor = hasRole('editor');
  const title = h('h1', null, sv.name);
  const summary = h('p', { class: 'muted saved-search-summary' }, describe(sv.query));

  const menu = editor ? menuButton({
    label: t('search.saved.actions', { name: sv.name }),
    icon: 'more',
    items: () => [
      { label: t('common.rename'), icon: 'edit', run: async () => {
        try {
          const out = await renameSearch(ctx.api, sv);
          if (out) {
            sv = out;
            title.textContent = sv.name;
            ctx.setTitle(sv.name);
          }
        } catch (e) {
          toastError(e);
        }
      } },
      { separator: true },
      { label: t('common.delete'), icon: 'trash', danger: true, run: async () => {
        try {
          if (await deleteSearch(ctx.api, sv)) ctx.navigate('/searches');
        } catch (e) {
          toastError(e);
        }
      } },
    ],
  }) : null;
  ctx.scope.add(bus.on('searches:changed', (d) => {
    if (d?.deleted === id) ctx.navigate('/searches', { replace: true });
  }));

  const grid = createMediaGrid(ctx, { query: { search: id }, group: 'day', empty: t('search.noResults') });
  await grid.ready;
  const el = h('section', { class: 'view view-saved-search' },
    h('div', { class: 'view-header' }, title,
      h('div', { class: 'row' },
        editor ? h('a', { class: 'button', href: `/searches/${id}/edit`, dataset: { action: 'edit-search' } }, icon('edit'), h('span', null, t('search.saved.edit'))) : null,
        menu)),
    summary, grid.el);
  return { el, title: sv.name, destroy: () => grid.destroy(), update: (c) => grid.update(c) };
}
