// History-API router with lazily loaded views.
//
// Routes are declared in js/routes.js (one line each):
//
//   route('/events/:id', () => import('./views/events/detail.js'), { title: 'nav.events', nav: 'events' })
//
// A view module's default export is the view function:
//
//   export default async function EventView(ctx) {
//     const ev = await ctx.api.get(`/events/${ctx.params.id}`);
//     return h('section', { class: 'view' }, h('h1', null, ev.name));
//   }
//
// It returns a Node or { el, destroy?, title?, update? } (may be async). The context:
//   ctx.params   route params, decoded ({ id: '5' })
//   ctx.query    URLSearchParams of the location
//   ctx.path     the matched pathname
//   ctx.route    the route record (pattern + meta)
//   ctx.signal   aborted when the user navigates away
//   ctx.api      api client bound to ctx.signal (use it for every request)
//   ctx.scope    Scope disposed on navigation (listeners, timers, subscriptions)
//   ctx.navigate navigate(to, opts)
//   ctx.setTitle set document.title (the route's meta.title is used otherwise)
//
// Navigation: every same-origin <a href> click is routed (unless it has target,
// download, data-native or a modifier key). Code calls navigate('/path?x=1').
// When only the query changes and the view instance has update(ctx), the router
// calls it instead of re-rendering (return false from update() to re-render).

import { api, isAbort } from './api.js';
import { Scope, toInstance } from './component.js';
import { focus, h, announce } from './dom.js';
import { t } from './i18n.js';
import { bus } from './store.js';

const routes = [];
let outlet = null;
let renderLayout = null;
let guard = null;
let errorView = null;
let current = null; // { record, params, path, search, instance, scope, controller }
let navToken = 0;
let started = false;

/**
 * Declares a route.
 * @param {string} pattern  "/events/:id"; "*" matches anything (not-found)
 * @param {() => Promise<{default: Function}>} load  lazy module loader
 * @param {object} [meta]
 *   title   i18n key or function(ctx) → string for document.title
 *   nav     id of the navigation entry to highlight
 *   public  true for routes that work without a session (login, setup)
 *   role    minimum role: "viewer" | "editor" | "admin" (default viewer)
 *   layout  "shell" (default) or "public"
 */
export function route(pattern, load, meta = {}) {
  const keys = [];
  let regex;
  if (pattern === '*') {
    regex = /^.*$/;
  } else {
    const src = pattern
      .replace(/\/+$/, '')
      .split('/')
      .map((seg) => {
        if (seg.startsWith(':')) {
          keys.push(seg.slice(1));
          return '([^/]+)';
        }
        return seg.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
      })
      .join('/');
    regex = new RegExp(`^${src || ''}/?$`);
  }
  return { pattern, load, meta, keys, regex };
}

/** Registers route records (order matters: first match wins). */
export function defineRoutes(list) {
  routes.push(...list);
}

/** All registered routes (navigation building, tests). */
export function allRoutes() {
  return routes.slice();
}

/** Finds the route for a pathname. */
export function match(pathname) {
  for (const record of routes) {
    const m = record.regex.exec(pathname);
    if (!m) continue;
    const params = {};
    record.keys.forEach((k, i) => {
      try {
        params[k] = decodeURIComponent(m[i + 1]);
      } catch {
        params[k] = m[i + 1];
      }
    });
    return { record, params };
  }
  return null;
}

/** The current route ({ record, params, path, query }) or null before the first render. */
export function currentRoute() {
  if (!current) return null;
  return { record: current.record, params: current.params, path: current.path, query: new URLSearchParams(current.search) };
}

/**
 * Starts the router.
 * @param {object} opts
 * @param {(record) => HTMLElement} opts.layout  returns the outlet for a route (app.js builds the shell)
 * @param {(target) => string|null|Promise<string|null>} [opts.guard] returns a redirect path or null
 * @param {(error, ctx) => Node} [opts.errorView] renders a load/render failure
 */
export function start(opts) {
  if (started) return;
  started = true;
  renderLayout = opts.layout;
  guard = opts.guard ?? null;
  errorView = opts.errorView ?? null;
  if ('scrollRestoration' in history) history.scrollRestoration = 'manual';
  entryKey = stampEntry(history.state);
  window.addEventListener('popstate', (e) => {
    // The entry just left already has its position recorded (scroll listener).
    const known = typeof e.state?.key === 'string'; // traversal to an existing entry
    entryKey = stampEntry(e.state);
    // An in-page fragment (#main skip link) changes only the hash: nothing to
    // render; on Back/Forward between such entries restore their positions.
    if (current && current.path === location.pathname && current.search === location.search) {
      if (known && scrollPositions.has(entryKey)) window.scrollTo(0, scrollPositions.get(entryKey));
      return;
    }
    bus.emit('route:leaving', { popstate: true });
    render(location.pathname, location.search, { restoreScroll: scrollPositions.get(entryKey) ?? 0 });
  });
  document.addEventListener('click', onLinkClick);
  // Scroll positions per history entry, recorded synchronously while scrolling:
  // on Back/Forward the entry being left can no longer be written to.
  window.addEventListener('scroll', () => {
    scrollPositions.set(entryKey, window.scrollY);
  }, { passive: true });
  render(location.pathname, location.search, {});
}

function onLinkClick(e) {
  if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
  const a = e.target instanceof Element ? e.target.closest('a[href]') : null;
  if (!a || a.target || a.hasAttribute('download') || a.dataset.native !== undefined) return;
  const url = new URL(a.href, location.href);
  if (url.origin !== location.origin || /^\/api(\/|$)/.test(url.pathname)) return;
  if (url.pathname === location.pathname && url.search === location.search && url.hash) return;
  e.preventDefault();
  navigate(url.pathname + url.search + url.hash);
}

const scrollPositions = new Map(); // history entry key → scrollY (this page load)
let entryKey = null;

function newKey() {
  return Math.random().toString(36).slice(2) + Date.now().toString(36);
}

/** Returns the entry's key, giving the current entry one if it has none. */
function stampEntry(state) {
  if (state && typeof state.key === 'string') return state.key;
  const key = newKey();
  try {
    history.replaceState({ ...(state ?? {}), key }, '');
  } catch {
    // Ignore (state not cloneable etc.).
  }
  return key;
}

/**
 * Navigates to a same-origin path. Options: { replace: boolean }.
 * Returns a promise resolved when the new view rendered. Other origins are refused
 * (open-redirect guard); leave the app with location.assign() explicitly.
 */
export function navigate(to, { replace = false } = {}) {
  const url = new URL(to, location.href);
  if (url.origin !== location.origin) {
    console.error('router: refusing to navigate to another origin', url.origin);
    return Promise.resolve();
  }
  bus.emit('route:leaving', { popstate: false });
  scrollPositions.set(entryKey, window.scrollY);
  const target = url.pathname + url.search + url.hash;
  entryKey = newKey();
  if (replace) history.replaceState({ key: entryKey }, '', target);
  else history.pushState({ key: entryKey }, '', target);
  // A full render starts at the top; a query-only update keeps the position.
  return render(url.pathname, url.search, {});
}

/** Re-renders the current location (e.g. after a language change). */
export function reload() {
  return render(location.pathname, location.search, { force: true, restoreScroll: window.scrollY });
}

function setRouteState(state, pattern) {
  const root = document.documentElement;
  root.dataset.routeState = state;
  if (pattern !== undefined) root.dataset.route = pattern;
}

function titleOf(record, ctx) {
  const title = record.meta.title;
  if (typeof title === 'function') return title(ctx);
  if (typeof title === 'string') return t(title);
  return '';
}

async function render(pathname, search, { restoreScroll, force = false }) {
  const token = ++navToken;
  const found = match(pathname);
  if (!found) {
    console.error('router: no route matches', pathname);
    return;
  }
  const { record, params } = found;

  if (guard) {
    const redirect = await guard({ record, params, path: pathname, search });
    if (token !== navToken) return;
    if (redirect && redirect !== pathname + search) {
      const u = new URL(redirect, location.href);
      if (u.origin !== location.origin) throw new Error('router: guard redirected to another origin');
      history.replaceState({ key: entryKey }, '', u.pathname + u.search + u.hash);
      return render(u.pathname, u.search, {});
    }
  }

  // Same route, only the query changed: let the view update itself.
  if (!force && current && current.record === record && current.path === pathname && current.instance?.update) {
    // Each update gets its own signal; a newer update aborts the previous one so a
    // slow older response cannot overwrite newer data.
    current.updateController?.abort();
    current.unlinkUpdate?.();
    const uc = new AbortController();
    current.updateController = uc;
    const parent = current.controller.signal;
    const onParentAbort = () => uc.abort();
    parent.addEventListener('abort', onParentAbort, { once: true });
    // Unlinked when superseded, so a view updating often does not pile up listeners.
    current.unlinkUpdate = () => parent.removeEventListener('abort', onParentAbort);
    const ctx = { ...current.ctx, query: new URLSearchParams(search), signal: uc.signal, api: api.with(uc.signal) };
    current.search = search;
    current.ctx = ctx;
    let handled = false;
    try {
      handled = (await current.instance.update(ctx)) !== false;
    } catch (e) {
      if (isAbort(e)) return;
      console.error('view update failed', e);
    }
    if (token !== navToken) return;
    if (handled) {
      // Back/Forward between query-only entries restores their positions.
      if (restoreScroll !== undefined) window.scrollTo(0, restoreScroll);
      bus.emit('route:changed', { route: currentRoute() });
      return;
    }
  }

  // Leave the current view.
  if (current) {
    current.controller.abort();
    try {
      current.instance?.destroy();
    } catch (e) {
      console.error('view destroy failed', e);
    }
    current.scope.dispose();
    current = null;
  }

  const target = renderLayout(record);
  const controller = new AbortController();
  const scope = new Scope();
  const ctx = {
    params,
    query: new URLSearchParams(search),
    path: pathname,
    route: record,
    signal: controller.signal,
    api: api.with(controller.signal),
    scope,
    navigate,
    setTitle: (s) => {
      document.title = s ? `${s} · Gallery` : 'Gallery';
    },
  };
  current = { record, params, path: pathname, search, instance: null, scope, controller, ctx };
  setRouteState('loading', record.pattern);
  target.setAttribute('aria-busy', 'true');
  // The old view's DOM stays until the new one is ready; it must not take input.
  target.inert = true;

  // A loading note only for slow loads, so fast views do not flicker.
  const slow = setTimeout(() => {
    if (token === navToken) {
      target.replaceChildren(h('p', { class: 'route-loading', role: 'status' }, t('common.loading')));
      target.inert = false; // the stale view is gone; let assistive tech read the note
    }
  }, 200);

  let instance;
  try {
    const mod = await record.load();
    if (token !== navToken) return;
    const view = mod.default;
    if (typeof view !== 'function') throw new Error(`view module for ${record.pattern} has no default export`);
    instance = toInstance(await view(ctx));
  } catch (e) {
    clearTimeout(slow);
    if (token !== navToken) return;
    // (An AbortError while still current is not a navigation: show it as a failure.)
    console.error(`view ${record.pattern} failed`, e);
    instance = toInstance(errorView ? errorView(e, ctx) : h('p', null, String(e)));
    setRouteState('error');
  }
  clearTimeout(slow);
  if (token !== navToken) {
    instance?.destroy?.();
    return;
  }
  current.instance = instance;
  target.replaceChildren(instance.el);
  target.removeAttribute('aria-busy');
  target.inert = false;

  const title = instance.title ?? titleOf(record, ctx);
  ctx.setTitle(title);
  window.scrollTo(0, restoreScroll ?? 0);
  // Focus the view heading (or the outlet) so keyboard and screen-reader users
  // start at the new content.
  const heading = target.querySelector('h1');
  if (heading) {
    if (!heading.hasAttribute('tabindex')) heading.setAttribute('tabindex', '-1');
    focus(heading);
  } else {
    focus(target);
  }
  if (title) announce(title);
  if (document.documentElement.dataset.routeState !== 'error') setRouteState('ready');
  bus.emit('route:changed', { route: currentRoute() });
}
