// Searches: the ad-hoc search bar (filters in the URL) with results in the shared
// grid, and — without filters — the saved searches (open, edit, delete, new).

import { h } from '../../core/dom.js';
import { formatRelative } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { hasRole } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { menuButton } from '../../core/ui/menu.js';
import { toastError } from '../../core/ui/toast.js';
import { createMediaGrid } from '../../media/grid.js';
import '../organize/bulk.js';
import { deleteSearch, renameSearch } from './actions.js';
import { createAdhocBar } from './adhoc.js';
import { describe } from './describe.js';
import { ADHOC_KEYS, adhocFromQuery, adhocToMedia, adhocToSearch, hasAdhoc } from './query.js';
import './strings.js';

function sameFilters(a, b) {
  return adhocToSearch(a) === adhocToSearch(b);
}

export default async function SearchesView(ctx) {
  const editor = hasRole('editor');
  let filters = adhocFromQuery(ctx.query);
  let grid = null;
  const results = h('div', { class: 'search-results' });
  const savedHost = h('div', { class: 'saved-searches' });

  const bar = ctx.scope.own(createAdhocBar({
    api: ctx.api,
    filters,
    navigate: (to) => ctx.navigate(to),
    onChange: (next) => {
      // Typing refines one history entry; adding/removing chips makes new ones.
      const onlyText = sameFilters({ ...next, q: undefined }, { ...filters, q: undefined });
      ctx.navigate(`/searches${adhocToSearch(next)}`, { replace: onlyText });
    },
  }));

  async function showResults() {
    grid?.destroy();
    grid = null;
    results.replaceChildren();
    if (!hasAdhoc(filters)) {
      results.hidden = true;
      savedHost.hidden = false;
      return;
    }
    results.hidden = false;
    savedHost.hidden = true;
    // The grid reads ?view= from the context it was made with: give it this view's
    // scope/api with the current query.
    grid = createMediaGrid({ ...ctx, query: currentQuery }, { query: adhocToMedia(filters), group: 'day', empty: t('search.noResults') });
    results.append(grid.el);
    await grid.ready;
  }

  async function renderSaved() {
    const list = [];
    try {
      for await (const items of ctx.api.pages('/searches')) list.push(...items);
    } catch (e) {
      toastError(e);
    }
    list.sort((a, b) => a.name.localeCompare(b.name));
    const cards = list.map((sv) => h('li', { class: 'card saved-search', dataset: { searchId: sv.id } },
      h('div', { class: 'row-between' },
        h('a', { href: `/searches/${sv.id}`, class: 'saved-search-name' }, icon('search'), h('strong', null, sv.name)),
        editor ? menuButton({
          label: t('search.saved.actions', { name: sv.name }),
          icon: 'more',
          items: () => [
            { label: t('search.saved.edit'), icon: 'edit', run: () => ctx.navigate(`/searches/${sv.id}/edit`) },
            { label: t('common.rename'), run: () => renameSearch(ctx.api, sv).catch(toastError) },
            { separator: true },
            { label: t('common.delete'), icon: 'trash', danger: true, run: () => deleteSearch(ctx.api, sv).catch(toastError) },
          ],
        }) : null),
      h('p', { class: 'muted small saved-search-summary' }, describe(sv.query)),
      h('p', { class: 'muted small' }, t('search.saved.updated', { when: formatRelative(sv.updated_at) }))));
    savedHost.replaceChildren(
      h('div', { class: 'row-between' }, h('h2', null, t('search.saved.title')),
        editor ? h('a', { class: 'button primary', href: '/searches/new', dataset: { action: 'new-search' } }, icon('plus'), h('span', null, t('search.saved.new'))) : null),
      list.length ? h('ul', { class: 'list-plain saved-search-list' }, cards) : h('p', { class: 'muted' }, t('search.saved.none')));
  }

  let currentQuery = ctx.query;
  ctx.scope.add(bus.on('searches:changed', () => {
    renderSaved();
  }));
  ctx.scope.add(() => grid?.destroy());

  await Promise.all([renderSaved(), showResults()]);

  const el = h('section', { class: 'view view-searches' },
    h('div', { class: 'view-header' }, h('h1', null, t('nav.searches'))),
    bar.el, results, savedHost);

  return {
    el,
    update(next) {
      const keys = Array.from(next.query.keys());
      if (keys.some((k) => k !== 'view' && !ADHOC_KEYS.includes(k))) return false;
      const nf = adhocFromQuery(next.query);
      currentQuery = next.query;
      if (sameFilters(nf, filters)) return grid ? grid.update({ ...ctx, query: next.query }) : true;
      filters = nf;
      bar.set(filters);
      showResults().catch(toastError);
      return true;
    },
  };
}
