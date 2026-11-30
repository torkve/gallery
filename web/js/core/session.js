// The logged-in user and auth state.
//
//   import { session, hasRole } from '../core/session.js';
//   session.get().user          // { id, username, display_name, role } or null
//   hasRole('editor')           // role hierarchy viewer < editor < admin
//   ctx.scope.add(session.select((s) => s.user, renderUser));

import { api, ApiError } from './api.js';
import { bus, createStore } from './store.js';

const RANK = { viewer: 1, editor: 2, admin: 3 };

export const session = createStore({
  ready: false,
  setupRequired: false,
  user: null,
  methods: ['passkey', 'password'],
});

/** Whether the current user has at least `role`. */
export function hasRole(role) {
  const user = session.get().user;
  if (!user) return false;
  return (RANK[user.role] ?? 0) >= (RANK[role] ?? 99);
}

/** Loads GET /auth/state into the session store. */
export async function loadAuthState() {
  const s = await api.get('/auth/state', { auth: false });
  setUser(s.user ?? null, { setupRequired: !!s.setup_required, methods: s.methods ?? [] });
  return session.get();
}

/** Sets the current user (after login, re-auth or logout). */
export function setUser(user, extra = {}) {
  const prev = session.get().user;
  if (user) lastUserId = user.id;
  session.set({ ready: true, user, ...extra });
  if (
    (prev?.id ?? null) !== (user?.id ?? null) ||
    prev?.role !== user?.role ||
    prev?.display_name !== user?.display_name
  ) {
    bus.emit('auth:changed', { user });
  }
}

let lastUserId = null;

/** Id of the last user this page knew (survives an expired session), or null. */
export function lastKnownUserId() {
  return lastUserId;
}

/** Deletes every Cache Storage entry and tells the service worker to do the same. */
export async function clearOfflineCaches() {
  try {
    navigator.serviceWorker?.controller?.postMessage({ type: 'clear-caches' });
  } catch {
    // No controller.
  }
  try {
    if (window.caches) {
      const keys = await caches.keys();
      await Promise.all(keys.map((k) => caches.delete(k)));
    }
  } catch {
    // Cache Storage unavailable.
  }
}

/**
 * Logs out: POST /auth/logout (the server also answers Clear-Site-Data), clears
 * the static-shell caches, and reloads into the login page so no private state
 * stays in memory.
 */
export async function logout() {
  try {
    await api.post('/auth/logout', {}, { auth: false, reauth: false });
  } catch (e) {
    // Already signed out is fine; anything else means the session cookie is still
    // valid, so do not pretend otherwise: the caller shows the error.
    if (!(e instanceof ApiError && e.code === 'unauthenticated')) throw e;
  }
  await clearOfflineCaches();
  try {
    sessionStorage.removeItem('gallery.reauth');
  } catch {
    // ignore
  }
  location.assign('/login');
}

/**
 * A safe post-login destination from a `next` query value: a same-origin path
 * ("/…", not "//…"), not an auth page. Falls back to "/".
 */
export function safeNext(next) {
  if (typeof next !== 'string' || !next.startsWith('/') || next.startsWith('//') || next.startsWith('/\\')) return '/';
  try {
    const u = new URL(next, location.origin);
    if (u.origin !== location.origin) return '/';
    // Validate what is returned, after normalisation: "/.//evil.com" parses to the
    // pathname "//evil.com", which a later navigation would treat as another host.
    const p = u.pathname;
    if (!p.startsWith('/') || p.startsWith('//') || p.includes('\\')) return '/';
    if (['/login', '/setup', '/invite'].includes(p) || p === '/api' || p.startsWith('/api/')) return '/';
    return p + u.search + u.hash;
  } catch {
    return '/';
  }
}
