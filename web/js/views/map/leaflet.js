// Vendored Leaflet (web/vendor/leaflet, see its README.txt) and the pieces every
// map of 8d shares: the stylesheet, /map/config (tile proxy + attributions), the
// tile layer, a text-only attribution control and DOM-built marker icons.
//
// CSP: Leaflet styles elements through the CSSOM (allowed). Its markup-string paths
// are avoided here — no attribution/layers controls, DivIcons get Elements, popups
// and tooltips are not used.

import { apiUrl } from '../../core/api.js';
import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import './strings.js';

const LEAFLET_JS = '../../../vendor/leaflet/leaflet-src.esm.js';
const LEAFLET_CSS = '/vendor/leaflet/leaflet.css';
const DEFAULT_TILES = '/map/tiles/{z}/{x}/{y}';

let modPromise = null;
let cssPromise = null;
let configPromise = null;

function loadCss() {
  if (!cssPromise) {
    cssPromise = new Promise((resolve) => {
      const existing = document.querySelector('link[data-leaflet]');
      if (existing) {
        resolve();
        return;
      }
      const link = h('link', { rel: 'stylesheet', href: LEAFLET_CSS, dataset: { leaflet: '' } });
      link.addEventListener('load', () => resolve(), { once: true });
      link.addEventListener('error', () => resolve(), { once: true });
      document.head.append(link);
    });
  }
  return cssPromise;
}

/** The Leaflet module (and its stylesheet, loaded once). */
export async function leaflet() {
  if (!modPromise) modPromise = import(LEAFLET_JS);
  const [L] = await Promise.all([modPromise, loadCss()]);
  return L;
}

/** GET /map/config once per page (falls back to the proxy defaults). */
export function mapConfig(api) {
  if (!configPromise) {
    configPromise = api.get('/map/config').catch((e) => {
      configPromise = null;
      if (e?.name === 'AbortError') throw e;
      return { tile_url: `/api/v1${DEFAULT_TILES}`, max_zoom: 18, tile_attribution: '', places_attribution: '' };
    });
  }
  return configPromise;
}

/** The tile URL template: same-origin API paths only (the CSP allows nothing else). */
export function tileTemplate(config) {
  let path = String(config?.tile_url ?? '');
  if (path.startsWith('/api/v1/')) path = path.slice('/api/v1'.length);
  if (!/^\/map\/[A-Za-z0-9_./{}-]+$/.test(path) || !path.includes('{z}')) path = DEFAULT_TILES;
  return apiUrl(path);
}

/** Tile layer from the server proxy. */
export function tileLayer(L, config) {
  return L.tileLayer(tileTemplate(config), {
    maxZoom: Math.min(22, Math.max(1, Number(config?.max_zoom) || 18)),
    minZoom: 1,
    crossOrigin: false,
  });
}

/** A text-only attribution control (Leaflet's own one renders HTML strings). */
export function attributionControl(L, config, { places = true } = {}) {
  const Ctl = L.Control.extend({
    options: { position: 'bottomright' },
    onAdd() {
      const parts = [t('map.leaflet')];
      if (config?.tile_attribution) parts.push(String(config.tile_attribution));
      if (places && config?.places_attribution) parts.push(String(config.places_attribution));
      const el = h('div', { class: 'leaflet-control map-attribution', role: 'note', 'aria-label': t('map.attribution') }, parts.join(' | '));
      L.DomEvent.disableClickPropagation(el);
      return el;
    },
  });
  return new Ctl();
}

/** A pin marker icon built from DOM nodes. */
export function pinIcon(L, label) {
  const el = h('span', { class: 'map-pin', role: 'img', 'aria-label': label ?? t('location.pin') });
  return L.divIcon({ html: el, className: 'map-pin-icon', iconSize: [26, 36], iconAnchor: [13, 34] });
}

/** Makes a fresh map in `container` with the proxy tiles and the attribution. */
export async function createMap(api, container, opts = {}) {
  const [L, config] = await Promise.all([leaflet(), mapConfig(api)]);
  const map = L.map(container, {
    attributionControl: false,
    zoomControl: false,
    worldCopyJump: true,
    minZoom: 1,
    maxZoom: Math.min(22, Math.max(1, Number(config?.max_zoom) || 18)),
    ...opts.map,
  });
  if (opts.zoomControl !== false) {
    L.control.zoom({ zoomInTitle: t('map.zoomIn'), zoomOutTitle: t('map.zoomOut') }).addTo(map);
  }
  tileLayer(L, config).addTo(map);
  attributionControl(L, config, { places: opts.placesAttribution !== false }).addTo(map);
  return { L, map, config };
}

/** "minLon,minLat,maxLon,maxLat" of Leaflet bounds (clamped to the world, wrapped). */
export function boundsToBbox(b) {
  const r = (v) => Math.round(v * 1e5) / 1e5;
  let w = b.getWest();
  let e = b.getEast();
  if (e - w >= 360) {
    w = -180;
    e = 180;
  } else {
    // Wrap into −180…180; a view across the antimeridian becomes min_lon > max_lon,
    // which the API reads as a box crossing it.
    const wrap = (x) => (x >= -180 && x <= 180 ? x : ((((x + 180) % 360) + 360) % 360) - 180);
    w = wrap(w);
    e = wrap(e);
  }
  const s = Math.max(-90, b.getSouth());
  const n = Math.min(90, b.getNorth());
  return `${r(w)},${r(s)},${r(e)},${r(n)}`;
}

/**
 * Parses "minLon,minLat,maxLon,maxLat" → Leaflet [[s, w], [n, e]] or null. A box
 * crossing the antimeridian (min_lon > max_lon) gets e + 360 (Leaflet's continuous
 * longitudes).
 */
export function parseBbox(s) {
  if (!s) return null;
  const parts = String(s).split(',');
  if (parts.length !== 4 || parts.some((x) => !x.trim())) return null;
  const v = parts.map(Number);
  if (v.some((x) => !Number.isFinite(x))) return null;
  const [w, so, e, n] = v;
  if (so < -90 || n > 90 || so > n || w < -180 || w > 180 || e < -180 || e > 180) return null;
  return [[so, w], [n, w > e ? e + 360 : e]];
}
