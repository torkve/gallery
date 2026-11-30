// Saved searches in the sidebar, nested under "Searches" (shell.setNavExtra):
// each links to its results; editors get a menu (edit, rename, delete) per entry
// and a "New search" link. Refreshed on `searches:changed`.

import { api } from '../../core/api.js';
import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { currentRoute, navigate } from '../../core/router.js';
import { hasRole, session } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { menuButton } from '../../core/ui/menu.js';
import { toastError } from '../../core/ui/toast.js';
import { setNavExtra } from '../../shell.js';
import { deleteSearch, renameSearch } from './actions.js';
import './strings.js';

const MAX = 50;
let list = [];
let loadedFor = null;
let loading = null;

async function load() {
  const user = session.get().user;
  if (!user) {
    list = [];
    loadedFor = null;
    return;
  }
  if (loading) return loading;
  loading = (async () => {
    try {
      const out = [];
      for await (const items of api.pages('/searches', { auth: false })) out.push(...items);
      out.sort((a, b) => a.name.localeCompare(b.name));
      list = out;
      loadedFor = user.id;
    } catch (e) {
      if (e?.code !== 'unauthenticated') console.warn('saved searches for the sidebar failed', e);
      list = [];
    } finally {
      loading = null;
    }
  })();
  return loading;
}

function activeId() {
  const r = currentRoute();
  if (!r || !r.record.pattern.startsWith('/searches/:id')) return null;
  return Number(r.params.id);
}

function build() {
  if (!session.get().user || !list.length) return null;
  const editor = hasRole('editor');
  const current = activeId();
  const shown = list.slice(0, MAX);
  return h('ul', { class: 'nav-sub', 'aria-label': t('search.saved.title'), dataset: { testid: 'nav-searches' } },
    shown.map((sv) => h('li', { class: 'nav-sub-item' },
      h('a', { href: `/searches/${sv.id}`, 'aria-current': sv.id === current ? 'page' : undefined, dataset: { searchId: sv.id } }, h('span', null, sv.name)),
      editor ? menuButton({
        label: t('search.saved.actions', { name: sv.name }),
        icon: 'more',
        class: 'nav-sub-menu',
        items: () => [
          { label: t('search.saved.edit'), icon: 'edit', run: () => navigate(`/searches/${sv.id}/edit`) },
          { label: t('common.rename'), run: () => renameSearch(api, sv).catch(toastError) },
          { separator: true },
          { label: t('common.delete'), icon: 'trash', danger: true, run: () => deleteSearch(api, sv).catch(toastError) },
        ],
      }) : null)),
    list.length > MAX ? h('li', { class: 'nav-sub-item' }, h('a', { href: '/searches' }, t('search.saved.all', { count: list.length }))) : null);
}

let installed = false;

/** Installs the sidebar block (idempotent). */
export function installSearchSidebar() {
  if (installed) return;
  installed = true;
  const refresh = () => load().then(() => setNavExtra('8c.searches', build, { after: 'searches' }));
  bus.on('searches:changed', refresh);
  bus.on('auth:changed', refresh);
  bus.on('route:changed', () => {
    // Highlight the open saved search (and load once a user is known).
    if (session.get().user && loadedFor !== session.get().user.id && !loading) {
      refresh();
      return;
    }
    for (const a of document.querySelectorAll('#nav a[data-search-id]')) {
      if (Number(a.dataset.searchId) === activeId()) a.setAttribute('aria-current', 'page');
      else a.removeAttribute('aria-current');
    }
  });
  refresh();
}
