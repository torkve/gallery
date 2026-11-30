// Gallery web client — bootstrap.
//
// Loads the auth state, wires the api layer's 401 / re-auth hooks, builds the shell
// and starts the router. Mock mode (?mock=1, see web/mock/mock.js) swaps the
// network transport for canned docs/api-examples payloads before anything loads.

import { setReauthHandler, setUnauthenticatedHandler } from './js/core/api.js';
import { h } from './js/core/dom.js';
import { errorMessage } from './js/core/errors.js';
import { t } from './js/core/i18n.js';
import { currentRoute, defineRoutes, navigate, reload, start } from './js/core/router.js';
import { hasRole, loadAuthState, safeNext, session, setUser } from './js/core/session.js';
import { bus } from './js/core/store.js';
import { applyTheme } from './js/core/theme.js';
import { ROUTES } from './js/routes.js';
import { outletFor, refreshShell } from './js/shell.js';
import { reauthenticate } from './js/views/auth/flows.js';

applyTheme();

const MOCK_KEY = 'gallery.mock';

/** The mock scenario from ?mock=… (remembered for the tab), or null. */
function mockScenario() {
  const q = new URLSearchParams(location.search);
  try {
    if (q.has('mock')) {
      const v = q.get('mock');
      if (v === '0' || v === 'off') sessionStorage.removeItem(MOCK_KEY);
      else sessionStorage.setItem(MOCK_KEY, v === '1' || v === '' ? 'admin' : v);
    }
    return sessionStorage.getItem(MOCK_KEY);
  } catch {
    return q.get('mock');
  }
}

function errorPanel(error, ctx) {
  return h('section', { class: 'view error-panel', dataset: { errorCode: error?.code ?? 'client' } },
    h('div', { class: 'view-header' }, h('h1', null, t('error.viewFailed'))),
    h('div', { class: 'card stack' },
      h('p', { class: 'notice notice-error' }, errorMessage(error)),
      h('div', { class: 'row' },
        h('button', { type: 'button', class: 'primary', on: { click: () => reload() } }, t('common.retry')),
        ctx?.path !== '/' ? h('a', { class: 'button', href: '/' }, t('notFound.home')) : null)));
}

function guard({ record, path, search }) {
  const s = session.get();
  const here = path + search;
  // (The dev stub reports a user while setup is still required: the user wins.)
  if (s.setupRequired && !s.user) return record.meta.mode === 'setup' ? null : '/setup';
  if (record.meta.mode === 'setup') return s.user ? '/' : '/login';
  if (record.meta.public) {
    if (record.meta.guestOnly && s.user) {
      return safeNext(new URLSearchParams(search).get('next'));
    }
    return null;
  }
  if (!s.user) return here === '/' ? '/login' : `/login?next=${encodeURIComponent(here)}`;
  if (record.meta.role && !hasRole(record.meta.role)) return '/forbidden';
  return null;
}

function bootError(e) {
  const el = document.getElementById('app');
  el.removeAttribute('aria-busy');
  el.className = 'boot';
  el.replaceChildren(h('div', { class: 'card stack' },
    h('h1', null, t('error.bootTitle')),
    h('p', null, errorMessage(e)),
    h('button', { type: 'button', class: 'primary', on: { click: () => location.reload() } }, t('common.retry'))));
  document.documentElement.dataset.routeState = 'error';
}

async function registerServiceWorker(mock) {
  if (!('serviceWorker' in navigator) || !window.isSecureContext) return;
  try {
    if (mock) {
      // The mock never runs under the service worker (stale shells confuse development).
      const regs = await navigator.serviceWorker.getRegistrations();
      await Promise.all(regs.map((r) => r.unregister()));
      return;
    }
    await navigator.serviceWorker.register('/sw.js', { scope: '/' });
    // Hand the worker the shell files this page already loaded (the whole module
    // graph was fetched before the worker existed), so an offline start works.
    const reg = await navigator.serviceWorker.ready;
    const urls = performance
      .getEntriesByType('resource')
      .map((e) => e.name)
      .filter((u) => u.startsWith(location.origin + '/') && !/^\/api(\/|$)/.test(new URL(u).pathname));
    reg.active?.postMessage({ type: 'precache', urls: ['/index.html', ...urls] });
  } catch (e) {
    console.warn('service worker registration failed', e);
  }
}

async function main() {
  const mock = mockScenario();
  if (mock) {
    try {
      const m = await import('/mock/mock.js');
      m.install(mock, new URLSearchParams(location.search));
    } catch (e) {
      console.error('mock mode unavailable (release builds do not ship it)', e);
    }
  }

  try {
    await loadAuthState();
  } catch (e) {
    bootError(e);
    return;
  }

  setUnauthenticatedHandler(() => {
    if (!session.get().user) return;
    setUser(null);
    const r = currentRoute();
    const here = location.pathname + location.search;
    if (!r?.record.meta.public) navigate(here === '/' ? '/login' : `/login?next=${encodeURIComponent(here)}`, { replace: true });
  });
  setReauthHandler(() => reauthenticate());

  bus.on('lang:changed', () => {
    refreshShell();
    reload();
  });

  defineRoutes(ROUTES);
  start({ layout: outletFor, guard, errorView: errorPanel });
  registerServiceWorker(!!mock);
}

main();
