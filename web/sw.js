// Service worker: caches only the static application shell so the app starts
// offline/fast. It never caches /api/ responses or media (those are private and
// served with Cache-Control: private/no-store), and it drops every cache when the
// page asks (logout) — the server's Clear-Site-Data on logout does the same.
//
// Strategy: network first for shell files (always fresh when online; the server
// revalidates them cheaply with ETags), falling back to the cached copy offline.
// Navigations fall back to the cached /index.html (the SPA entry point).

const CACHE = 'gallery-shell-v1';
const PRECACHE = ['/', '/index.html', '/app.js', '/css/app.css', '/manifest.webmanifest', '/icons/icon.svg'];
const isApi = (path) => path === '/api' || path.startsWith('/api/');
const SHELL = /^\/(?:$|index\.html$|app\.js$|manifest\.webmanifest$|(?:css|js|icons|vendor)\/)/;

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches
      .open(CACHE)
      .then((c) => c.addAll(PRECACHE))
      .catch(() => undefined)
      .then(() => self.skipWaiting()),
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

self.addEventListener('message', (event) => {
  if (event.data?.type === 'clear-caches') {
    event.waitUntil(caches.keys().then((keys) => Promise.all(keys.map((k) => caches.delete(k)))));
  } else if (event.data?.type === 'precache' && Array.isArray(event.data.urls)) {
    // The page loaded its module graph before this worker controlled it; it sends
    // the shell URLs it used so an offline start can resolve every import.
    const urls = event.data.urls
      .map((u) => {
        try {
          return new URL(u, self.location.origin);
        } catch {
          return null;
        }
      })
      .filter((u) => u && cacheable(u, { method: 'GET' }))
      .map((u) => u.pathname);
    event.waitUntil(
      caches
        .open(CACHE)
        .then((c) => Promise.all(urls.map((p) => c.match(p).then((hit) => hit || c.add(p).catch(() => undefined)))))
        .catch(() => undefined),
    );
  }
});

function cacheable(url, request) {
  if (request.method !== 'GET' || url.origin !== self.location.origin) return false;
  if (isApi(url.pathname) || url.pathname.startsWith('/mock/')) return false;
  return SHELL.test(url.pathname);
}

self.addEventListener('fetch', (event) => {
  const request = event.request;
  const url = new URL(request.url);
  if (request.mode === 'navigate' && url.origin === self.location.origin && !isApi(url.pathname)) {
    event.respondWith(
      fetch(request).catch(async () => (await caches.match('/index.html')) ?? Response.error()),
    );
    return;
  }
  if (!cacheable(url, request)) return;
  event.respondWith(
    fetch(request)
      .then((response) => {
        if (response.ok && response.type === 'basic') {
          const copy = response.clone();
          caches.open(CACHE).then((c) => c.put(request, copy)).catch(() => undefined);
        }
        return response;
      })
      .catch(async () => (await caches.match(request)) ?? Response.error()),
  );
});
