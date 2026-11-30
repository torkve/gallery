// Set or correct the location of one item or a selection: drop a pin on a map (drag
// to adjust) or search the geocoder's localities (GET /places/search — also places
// without any media); clear it. One item: PATCH /media/{id}
// {location}; several: POST /media/bulk {op: "set_location"}.

import { h, uid } from '../../core/dom.js';
import { formatNumber } from '../../core/format.js';
import { getLang, t } from '../../core/i18n.js';
import { bus } from '../../core/store.js';
import { confirmDialog, openDialog } from '../../core/ui/dialog.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { createMap, pinIcon } from './leaflet.js';
import './strings.js';

/** Display name of a place search result (`name_ru` in the Russian UI). */
export function searchName(x) {
  return (getLang() === 'ru' && x.name_ru) || x.name;
}

/** Saves a location (or null) for ids. */
export async function saveLocation(api, ids, location) {
  if (ids.length === 1) await api.patch(`/media/${ids[0]}`, { location });
  else await api.post('/media/bulk', { media: ids, op: 'set_location', args: { location } });
  bus.emit('media:changed', { ids });
}

/** Asks and clears the location of ids. Resolves to true when cleared. */
export async function clearLocation(api, ids) {
  const ok = await confirmDialog({ title: t('location.clear'), message: t('location.clearConfirm', { count: ids.length }), confirm: t('location.clear'), danger: true });
  if (!ok) return false;
  try {
    await saveLocation(api, ids, null);
    toast(t('location.cleared', { count: ids.length }), { type: 'success' });
    return true;
  } catch (e) {
    toastError(e);
    return false;
  }
}

/**
 * The location dialog. Resolves to { kind: 'saved', location } | { kind: 'cleared' }
 * | { kind: 'cancelled' }.
 * @param {{ api, ids: number[], initial?: {lat, lon}|null }} o
 */
export function locationDialog({ api, ids, initial = null }) {
  let pin = initial ? { lat: initial.lat, lon: initial.lon } : null;
  // Until the user moves the pin, Save keeps the stored point as it is (altitude and
  // full precision included).
  let moved = false;
  let outcome = { kind: 'cancelled' };
  const latId = uid('lat');
  const lonId = uid('lon');
  const lat = h('input', { id: latId, type: 'number', name: 'lat', step: 'any', min: '-90', max: '90', value: pin ? String(round(pin.lat)) : '' });
  const lon = h('input', { id: lonId, type: 'number', name: 'lon', step: 'any', min: '-180', max: '180', value: pin ? String(round(pin.lon)) : '' });
  const err = h('p', { class: 'form-error', role: 'alert', hidden: true });
  const mapEl = h('div', { class: 'location-map', dataset: { testid: 'location-map' } });
  const searchId = uid('place-q');
  const search = h('input', { id: searchId, type: 'search', name: 'place', autocomplete: 'off', placeholder: t('location.searchPlaceholder'), role: 'combobox', 'aria-expanded': 'false', 'aria-autocomplete': 'list' });
  const results = h('ul', { class: 'location-results', role: 'listbox', hidden: true, id: uid('place-results') });
  search.setAttribute('aria-controls', results.id);
  let map = null;
  let marker = null;
  let L = null;

  function setPin(p, { pan = false, zoom, user = true } = {}) {
    if (user) moved = true;
    pin = { lat: Math.max(-90, Math.min(90, p.lat)), lon: ((((p.lon + 180) % 360) + 360) % 360) - 180 };
    lat.value = String(round(pin.lat));
    lon.value = String(round(pin.lon));
    err.hidden = true;
    if (!map) return;
    if (!marker) {
      marker = L.marker([pin.lat, pin.lon], { icon: pinIcon(L), draggable: true, keyboard: true, title: t('location.pin') }).addTo(map);
      marker.on('dragend', () => {
        const ll = marker.getLatLng();
        setPin({ lat: ll.lat, lon: ll.lng });
      });
    } else {
      marker.setLatLng([pin.lat, pin.lon]);
    }
    if (zoom !== undefined) map.setView([pin.lat, pin.lon], zoom);
    else if (pan) map.panTo([pin.lat, pin.lon]);
  }

  const fromInputs = () => {
    const a = Number(lat.value);
    const b = Number(lon.value);
    if (lat.value === '' || lon.value === '' || !Number.isFinite(a) || !Number.isFinite(b) || a < -90 || a > 90 || b < -180 || b > 180) return null;
    return { lat: a, lon: b };
  };
  const onCoords = () => {
    const p = fromInputs();
    if (p) setPin(p, { pan: true });
  };
  lat.addEventListener('change', onCoords);
  lon.addEventListener('change', onCoords);
  const typedByUser = () => {
    moved = true;
  };
  lat.addEventListener('input', typedByUser);
  lon.addEventListener('input', typedByUser);

  let searchTimer = 0;
  let searchCtl = null;
  let options = [];
  let active = -1;
  function renderResults(items) {
    options = items;
    active = items.length ? 0 : -1;
    results.replaceChildren(...(items.length ? items.map((x, i) => h('li', {
      role: 'option', id: `${results.id}-${i}`, class: 'location-result', 'aria-selected': String(i === active),
      on: { pointerdown: (e) => { e.preventDefault(); choose(i); } },
    }, h('span', null, searchName(x)), h('span', { class: 'muted small' }, ` ${[x.admin1 && x.admin1 !== x.name ? x.admin1 : null, x.country].filter(Boolean).join(', ')}`))) : [h('li', { class: 'muted', role: 'presentation' }, t('location.noResults'))]));
    results.hidden = false;
    search.setAttribute('aria-expanded', 'true');
  }
  function choose(i) {
    const x = options[i];
    if (!x) return;
    results.hidden = true;
    search.setAttribute('aria-expanded', 'false');
    search.value = searchName(x);
    setPin({ lat: x.lat, lon: x.lon }, { zoom: 12 });
  }
  search.addEventListener('input', () => {
    clearTimeout(searchTimer);
    // A response for an older query must never show up.
    searchCtl?.abort();
    searchCtl = null;
    const q = search.value.trim();
    if (!q) {
      results.hidden = true;
      return;
    }
    searchTimer = setTimeout(async () => {
      searchCtl?.abort();
      searchCtl = new AbortController();
      try {
        // The geocoder's localities, also places without any media yet.
        const page = await api.with(searchCtl.signal).get('/places/search', { query: { q, limit: 10 } });
        if (search.value.trim() === q) renderResults(page.items ?? []);
      } catch (e) {
        if (e?.name !== 'AbortError') toastError(e);
      }
    }, 250);
  });
  search.addEventListener('keydown', (e) => {
    if (results.hidden || !options.length) return;
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      active = (active + (e.key === 'ArrowDown' ? 1 : options.length - 1)) % options.length;
      Array.from(results.children).forEach((li, j) => li.setAttribute('aria-selected', String(j === active)));
      search.setAttribute('aria-activedescendant', `${results.id}-${active}`);
    } else if (e.key === 'Enter') {
      e.preventDefault();
      choose(active);
    } else if (e.key === 'Escape' && !results.hidden) {
      // The first Escape closes the result list; with no list it closes the dialog.
      e.preventDefault();
      e.stopPropagation();
      results.hidden = true;
      search.setAttribute('aria-expanded', 'false');
    }
  });
  search.addEventListener('blur', () => {
    results.hidden = true;
    search.setAttribute('aria-expanded', 'false');
  });

  async function save(location) {
    try {
      await saveLocation(api, ids, location);
      toast(t(location ? 'location.saved' : 'location.cleared', { count: ids.length }), { type: 'success' });
      outcome = location ? { kind: 'saved', location } : { kind: 'cleared' };
      return true;
    } catch (e) {
      toastError(e);
      return false;
    }
  }

  const d = openDialog({
    title: t('location.title', { count: ids.length }),
    wide: true,
    content: () => ({
      el: h('div', { class: 'location-dialog stack', dataset: { form: 'location' } },
        h('p', { class: 'muted small' }, t('location.hint')),
        h('div', { class: 'field location-search' }, h('label', { for: searchId }, t('location.search')), h('div', { class: 'person-picker-box' }, search, results)),
        mapEl,
        h('div', { class: 'row' },
          h('div', { class: 'field' }, h('label', { for: latId }, t('location.lat')), lat),
          h('div', { class: 'field' }, h('label', { for: lonId }, t('location.lon')), lon)),
        err),
      destroy() {
        clearTimeout(searchTimer);
        searchCtl?.abort();
        map?.remove();
      },
    }),
    actions: [
      ...(initial ? [{ label: t('location.clear'), danger: true, run: async () => { if (await save(null)) { d.close(null); } return false; } }] : []),
      { label: t('common.cancel'), value: null },
      {
        label: t('common.save'), primary: true,
        run: async () => {
          if (initial && !moved) {
            const keep = { lat: initial.lat, lon: initial.lon, ...(initial.alt !== null && initial.alt !== undefined ? { alt: initial.alt } : {}) };
            if (await save(keep)) d.close(keep);
            return false;
          }
          const typed = lat.value !== '' || lon.value !== '';
          const p = typed ? fromInputs() : pin;
          if (!p) {
            err.textContent = lat.value || lon.value ? t('location.invalid') : t('location.needPin');
            err.hidden = false;
            return false;
          }
          if (await save({ lat: p.lat, lon: p.lon })) d.close({ lat: p.lat, lon: p.lon });
          return false;
        },
      },
    ],
  });

  // The map needs the dialog laid out to measure itself.
  requestAnimationFrame(async () => {
    try {
      const made = await createMap(api, mapEl, { placesAttribution: false });
      if (!d.el.isConnected) {
        made.map.remove();
        return;
      }
      ({ L, map } = made);
      if (pin) map.setView([pin.lat, pin.lon], 12);
      else map.setView([30, 10], 2);
      map.invalidateSize();
      map.on('click', (e) => setPin({ lat: e.latlng.lat, lon: e.latlng.lng }));
      if (pin) setPin(pin, { user: false });
      mapEl.dataset.ready = 'true';
    } catch (e) {
      if (e?.name !== 'AbortError') toastError(e);
    }
  });

  return d.result.then(() => outcome);
}

function round(v) {
  return Math.round(v * 1e6) / 1e6;
}

/** "59.93863, 30.31413" */
export function formatCoords(loc) {
  return t('location.coords', { lat: formatNumber(Math.round(loc.lat * 1e5) / 1e5), lon: formatNumber(Math.round(loc.lon * 1e5) / 1e5) });
}
