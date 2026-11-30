// /map — located media on a Leaflet map: server-side clusters (GET /map/clusters)
// re-queried on every move/zoom (debounced, stale requests aborted), cluster markers
// with a count and a cover thumbnail; a click zooms in, or opens the shared grid of
// the cluster's bbox when there is nothing left to zoom. The view (bbox + zoom) and
// the timeline's filters live in the URL, so a map position is shareable.

import { api as unboundApi, apiUrl } from '../../core/api.js';
import { h } from '../../core/dom.js';
import { errorMessage } from '../../core/errors.js';
import { formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { tabs } from '../../core/ui/tabs.js';
import { apiFilters, filterBar, filterParams } from './filters.js';
import { boundsToBbox, createMap, parseBbox } from './leaflet.js';
import './strings.js';

const DEBOUNCE = 220;

export function mapTabs(path) {
  return tabs([
    { href: '/map', label: t('map.tab.map'), match: (p) => p === '/map' || p === '/map/media' },
    { href: '/map/places', label: t('map.tab.places'), match: (p) => p.startsWith('/map/places') },
  ], path, { label: t('map.title') });
}

/** The URL of the map at a position, keeping `filters` (URLSearchParams). */
export function mapUrl({ bbox, z, center }, filters) {
  const p = new URLSearchParams(filters ?? '');
  if (center) p.set('c', `${round(center[0])},${round(center[1])}`);
  if (bbox) p.set('bbox', bbox);
  if (z !== undefined && z !== null) p.set('z', String(z));
  const s = p.toString();
  return s ? `/map?${s}` : '/map';
}

function round(v) {
  return Math.round(v * 1e5) / 1e5;
}

function clusterIcon(L, c) {
  const size = c.count >= 1000 ? 64 : c.count >= 100 ? 58 : c.count >= 10 ? 52 : 46;
  const el = h('span', { class: 'map-cluster', dataset: { count: c.count, cover: c.cover, lat: c.lat, lon: c.lon } },
    h('img', { class: 'map-cluster-thumb', src: apiUrl(`/media/${c.cover}/thumb/256`), alt: '', loading: 'lazy', decoding: 'async', draggable: 'false' }),
    h('span', { class: 'map-cluster-count' }, formatNumber(c.count)));
  el.style.setProperty('--size', `${size}px`);
  return L.divIcon({ html: el, className: 'map-cluster-icon', iconSize: [size, size], iconAnchor: [size / 2, size / 2] });
}

export default async function MapView(ctx) {
  let query = ctx.query;
  const container = h('div', { class: 'map-canvas', dataset: { testid: 'map' } });
  const status = h('p', { class: 'map-status muted small', role: 'status', dataset: { testid: 'map-status' } });
  const notice = h('p', { class: 'notice notice-error', hidden: true });
  const filtersHost = h('div', { class: 'map-filter-host' });
  const showArea = h('a', { class: 'button map-show-area', href: '/map/media', dataset: { action: 'show-area' } }, t('map.showArea'));
  const root = h('section', { class: 'view view-wide view-map', dataset: { clusters: 'pending' } },
    h('div', { class: 'view-header' }, h('h1', null, t('map.title')), h('div', { class: 'actions' }, showArea)),
    mapTabs(ctx.path),
    filtersHost,
    notice,
    container,
    status);

  let map = null;
  let L = null;
  let layer = null;
  let lastUrl = null;
  let controller = null;
  let timer = 0;
  let maxZoom = 18;

  const renderFilters = () => {
    filtersHost.replaceChildren(filterBar(query, (p) => {
      const view = currentView();
      ctx.navigate(mapUrl(view ?? {}, p));
    }));
  };
  renderFilters();

  function currentView() {
    if (!map) return null;
    return { bbox: boundsToBbox(map.getBounds()), z: map.getZoom() };
  }

  function areaHref(bbox, extra = {}) {
    const p = filterParams(query);
    if (bbox) p.set('bbox', bbox);
    for (const [k, v] of Object.entries(extra)) p.set(k, String(v));
    return `/map/media?${p}`;
  }

  function syncUrl() {
    const v = currentView();
    if (!v) return;
    showArea.href = areaHref(v.bbox);
    const url = mapUrl(v, filterParams(query));
    if (url !== location.pathname + location.search) {
      lastUrl = url;
      ctx.navigate(url, { replace: true });
    }
  }

  function schedule() {
    clearTimeout(timer);
    timer = setTimeout(() => {
      load();
      syncUrl();
    }, DEBOUNCE);
  }

  async function load() {
    if (!map) return;
    controller?.abort();
    const c = new AbortController();
    controller = c;
    const onAbort = () => c.abort();
    ctx.signal.addEventListener('abort', onAbort, { once: true });
    root.dataset.clusters = 'loading';
    status.textContent = t('map.loading');
    try {
      const items = await unboundApi.with(c.signal).get('/map/clusters', {
        query: { zoom: map.getZoom(), bbox: boundsToBbox(map.getBounds()), ...apiFilters(query) },
      });
      if (controller !== c) return;
      draw(Array.isArray(items) ? items : []);
      notice.hidden = true;
    } catch (e) {
      if (e?.name === 'AbortError') return;
      if (controller !== c) return;
      layer?.clearLayers();
      notice.textContent = t('map.failed', { message: errorMessage(e) });
      notice.hidden = false;
      status.textContent = '';
      root.dataset.clusters = 'error';
      root.dataset.errorCode = e?.code ?? 'client';
    } finally {
      ctx.signal.removeEventListener('abort', onAbort);
    }
  }

  function draw(items) {
    layer.clearLayers();
    let total = 0;
    for (const c of items) {
      total += c.count;
      const m = L.marker([c.lat, c.lon], { icon: clusterIcon(L, c), keyboard: true, title: t('map.clusterOpen', { count: formatNumber(c.count) }), riseOnHover: true });
      m.on('click', () => open(c));
      layer.addLayer(m);
    }
    status.textContent = t('map.inView', { count: total });
    root.dataset.clusters = String(items.length);
    root.dataset.total = String(total);
  }

  function open(c) {
    const b = parseBbox(c.bbox);
    const zoom = map.getZoom();
    if (c.count > 1 && b && zoom < maxZoom) {
      const fit = map.getBoundsZoom(b, false, L.point(80, 80));
      const tiny = Math.abs(b[1][0] - b[0][0]) < 1e-6 && Math.abs(b[1][1] - b[0][1]) < 1e-6;
      if (!tiny) {
        if (fit > zoom) {
          map.flyToBounds(b, { maxZoom: Math.min(maxZoom, fit), padding: [40, 40], duration: 0.35 });
        } else {
          // The cluster already fits: zoom in on it by one step (its items lie
          // closer together than a grid cell at this zoom).
          map.setView([c.lat, c.lon], Math.min(maxZoom, zoom + 1));
        }
        return;
      }
    }
    ctx.navigate(areaHref(c.bbox, c.count === 1 ? { view: c.cover } : {}));
  }

  async function init() {
    // Leaflet measures its container: wait until the view is attached and laid out.
    await new Promise((resolve) => {
      const ro = new ResizeObserver(() => {
        if (container.clientWidth && container.clientHeight) {
          ro.disconnect();
          resolve();
        }
      });
      ro.observe(container);
      ctx.scope.add(() => ro.disconnect());
    });
    if (ctx.signal.aborted) return;
    let made;
    try {
      made = await createMap(ctx.api, container);
    } catch (e) {
      if (e?.name === 'AbortError') return;
      notice.textContent = t('map.failed', { message: errorMessage(e) });
      notice.hidden = false;
      root.dataset.clusters = 'error';
      return;
    }
    if (ctx.signal.aborted) {
      made.map.remove();
      return;
    }
    ({ L, map } = made);
    maxZoom = map.getMaxZoom();
    ctx.scope.add(() => map.remove());
    layer = L.layerGroup().addTo(map);
    const ro = new ResizeObserver(() => map.invalidateSize());
    ro.observe(container);
    ctx.scope.add(() => ro.disconnect());
    ctx.scope.add(() => {
      clearTimeout(timer);
      controller?.abort();
    });
    await setInitialView();
    map.on('moveend', schedule);
    root.dataset.ready = 'true';
    load();
    syncUrl();
  }

  async function setInitialView() {
    const b = parseBbox(query.get('bbox'));
    const z = Number(query.get('z'));
    const c = (query.get('c') ?? '').split(',').map(Number);
    if (c.length === 2 && c.every(Number.isFinite) && Number.isFinite(z) && query.get('z')) {
      map.setView(c, z, { animate: false });
    } else if (b && Number.isFinite(z) && query.get('z')) {
      map.setView([(b[0][0] + b[1][0]) / 2, (b[0][1] + b[1][1]) / 2], z, { animate: false });
    } else if (b) {
      map.fitBounds(b, { animate: false });
    } else {
      // No position yet: show where the photos are.
      map.setView([30, 10], 2, { animate: false });
      try {
        const all = await ctx.api.get('/map/clusters', { query: { zoom: 2, ...apiFilters(query) } });
        if (Array.isArray(all) && all.length) {
          const lats = all.map((x) => x.lat);
          const lons = all.map((x) => x.lon);
          map.fitBounds([[Math.min(...lats), Math.min(...lons)], [Math.max(...lats), Math.max(...lons)]], { padding: [60, 60], maxZoom: 12, animate: false });
        }
      } catch (e) {
        if (e?.name === 'AbortError') throw e;
        // load() shows the error.
      }
    }
  }

  init().catch((e) => {
    if (e?.name !== 'AbortError') console.error(e);
  });

  return {
    el: root,
    update(c) {
      const url = c.path + (c.query.toString() ? `?${c.query}` : '');
      const before = filterParams(query).toString();
      query = c.query;
      if (url === lastUrl) return true;
      if (!map) return false;
      const after = filterParams(query).toString();
      if (before !== after) {
        renderFilters();
        load();
        syncUrl();
        return true;
      }
      // Another position (Back/Forward, a link): move the map.
      setInitialView().then(() => load());
      return true;
    },
  };
}
