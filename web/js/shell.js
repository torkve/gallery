// The application shell: top bar, navigation, user menu, and the two layouts
// ("shell" for the app, "public" for login/setup). The router asks for the outlet
// of each route through outletFor(record).

import { fromTemplate, h, focus } from './core/dom.js';
import { t } from './core/i18n.js';
import { icon } from './core/icons.js';
import { formatCombo, listShortcuts, shortcut } from './core/keys.js';
import { currentRoute, navigate } from './core/router.js';
import { hasRole, logout, session } from './core/session.js';
import { bus } from './core/store.js';
import { openDialog } from './core/ui/dialog.js';
import { menuButton } from './core/ui/menu.js';
import { toastError } from './core/ui/toast.js';
import { NAV } from './routes.js';

let mode = null; // "shell" | "public"
let slots = null;
const app = () => document.getElementById('app');

function initials(name) {
  const parts = String(name || '?').trim().split(/\s+/);
  return (parts[0]?.[0] ?? '?').toUpperCase() + (parts[1]?.[0] ?? '').toUpperCase();
}

/** The keyboard shortcut help dialog ("?"). */
export function showShortcuts() {
  const list = listShortcuts();
  const groups = new Map();
  for (const s of list) {
    if (!groups.has(s.group)) groups.set(s.group, []);
    groups.get(s.group).push(s);
  }
  openDialog({
    title: t('shortcuts.title'),
    content: h('div', { class: 'stack' },
      [...groups.entries()].map(([group, items]) => h('section', null,
        h('h3', null, t(group)),
        h('dl', { class: 'shortcut-list' }, items.flatMap((s) => [h('dt', null, h('kbd', null, formatCombo(s.combo))), h('dd', null, t(s.description))]))))),
    actions: [{ label: t('common.close'), value: null, primary: true }],
  });
}

function setNavOpen(open) {
  if (!slots) return;
  app().classList.toggle('shell-nav-open', open);
  slots.navToggle.setAttribute('aria-expanded', String(open));
  slots.scrim.hidden = !open;
}

function buildNav() {
  const active = currentRoute()?.record.meta.nav;
  const sections = NAV.map((section) => {
    const items = section.items.filter((it) => !it.role || hasRole(it.role));
    if (!items.length) return null;
    return h('div', { class: 'nav-section' },
      h('ul', null, items.map((it) => h('li', null,
        h('a', { href: it.href, 'aria-current': it.id === active ? 'page' : undefined, dataset: { nav: it.id } }, icon(it.icon), h('span', null, t(it.label)))))));
  });
  slots.nav.setAttribute('aria-label', t('nav.label'));
  slots.nav.replaceChildren(...sections.filter(Boolean));
  for (const [, extra] of navExtras) appendNavExtra(extra);
}

// Sidebar extensions (8c: saved searches under "Searches"). A builder returns a
// Node (or null) appended inside the <li> of the NAV item `after`, or at the end of
// the sidebar without `after`. Builders run on every sidebar rebuild (language,
// user change) and when re-registered; links in them are routed as usual.
const navExtras = new Map(); // id → { build, after }

function appendNavExtra({ build, after }) {
  let node = null;
  try {
    node = build();
  } catch (e) {
    console.error('nav extra failed', e);
  }
  if (!node) return;
  const host = after ? slots.nav.querySelector(`a[data-nav="${after}"]`)?.closest('li') : null;
  (host ?? slots.nav).append(node);
}

/**
 * Adds (or replaces) a sidebar block; returns a function removing it. Call again
 * with the same id to refresh it (e.g. after the data it shows changed).
 * @param {string} id
 * @param {() => Node|null} build
 * @param {{ after?: string }} [opts]  NAV item id to nest under
 */
export function setNavExtra(id, build, { after } = {}) {
  navExtras.set(id, { build, after });
  if (mode === 'shell' && slots) buildNav();
  return () => {
    if (navExtras.get(id)?.build === build) {
      navExtras.delete(id);
      if (mode === 'shell' && slots) buildNav();
    }
  };
}

function buildActions() {
  const user = session.get().user;
  const help = h('button', { type: 'button', class: 'icon-button', 'aria-label': t('shortcuts.title'), title: t('shortcuts.title'), on: { click: showShortcuts } }, icon('help'));
  const userMenu = user
    ? menuButton({
        label: user.display_name || user.username,
        text: true,
        class: 'user-chip icon-button',
        items: () => [
          { heading: `${user.display_name} (${user.username})` },
          { label: t('nav.settings'), icon: 'settings', run: () => navigate('/settings') },
          { label: t('shortcuts.title'), icon: 'help', run: showShortcuts },
          { separator: true },
          { label: t('auth.logout'), icon: 'logout', run: () => logout().catch(toastError) },
        ],
      })
    : null;
  if (userMenu) {
    userMenu.replaceChildren(h('span', { class: 'avatar', 'aria-hidden': 'true' }, initials(user.display_name || user.username)), h('span', { class: 'user-name' }, user.display_name || user.username));
    userMenu.setAttribute('aria-label', t('nav.userMenu', { name: user.display_name || user.username }));
    userMenu.dataset.testid = 'user-menu';
  }
  slots.actions.replaceChildren(help, userMenu ?? '');
}

function buildShell() {
  const { root, slots: s } = fromTemplate('tpl-shell');
  slots = s;
  s.skip.textContent = t('nav.skip');
  s.navToggle.append(icon('menu'));
  s.navToggle.setAttribute('aria-label', t('nav.toggle'));
  s.navToggle.addEventListener('click', () => setNavOpen(!app().classList.contains('shell-nav-open')));
  s.scrim.addEventListener('click', () => setNavOpen(false));
  s.nav.addEventListener('click', (e) => {
    if (e.target instanceof Element && e.target.closest('a')) setNavOpen(false);
  });
  s.brand.replaceChildren(icon('logo'), h('span', null, t('app.name')));
  const el = app();
  el.className = 'app-shell';
  el.removeAttribute('aria-busy');
  el.replaceChildren(root);
  buildNav();
  buildActions();
}

function buildPublic() {
  const { root, slots: s } = fromTemplate('tpl-public');
  slots = s;
  s.footer.append(t('app.name'));
  const el = app();
  el.className = 'app-public';
  el.removeAttribute('aria-busy');
  el.replaceChildren(root);
}

/** Returns the outlet element for a route, building the needed layout. */
export function outletFor(record) {
  const want = record.meta.layout === 'public' ? 'public' : 'shell';
  if (want !== mode) {
    mode = want;
    if (want === 'shell') buildShell();
    else buildPublic();
  }
  return slots.main;
}

/** Rebuilds texts that depend on the language or the user (nav, menu). */
export function refreshShell() {
  if (mode === 'shell') {
    // Rebuild from scratch so template texts (skip link, labels) follow the language.
    mode = null;
  }
}

function onRouteChanged() {
  if (mode !== 'shell') return;
  const active = currentRoute()?.record.meta.nav;
  for (const a of slots.nav.querySelectorAll('a[data-nav]')) {
    if (a.dataset.nav === active) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  }
}

bus.on('route:changed', onRouteChanged);
bus.on('auth:changed', () => {
  if (mode === 'shell') {
    buildNav();
    buildActions();
  }
});

// Global shortcuts.
shortcut('?', showShortcuts, { description: 'shortcuts.help' });
shortcut('Escape', () => {
  if (!app().classList.contains('shell-nav-open')) return false;
  setNavOpen(false);
  focus(slots?.navToggle);
  return true;
}, { hidden: true });
