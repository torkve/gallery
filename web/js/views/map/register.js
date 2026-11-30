// 8d map hooks in the shared grid and viewer (js/media/extensions.js): the viewer's
// mini-map slot (place, coordinates, set/clear location) and the bulk-bar location
// actions. Loaded at start-up.

import { api as unboundApi } from '../../core/api.js';
import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { hasRole } from '../../core/session.js';
import { registerBulkAction, registerViewerSlot } from '../../media/extensions.js';
import './strings.js';

const inLibrary = ({ context }) => context !== 'trash';

registerBulkAction({
  id: 'map.setLocation',
  group: 'location',
  order: 10,
  label: 'location.bulkSet',
  icon: 'map',
  available: inLibrary,
  async run({ ids, api }) {
    const { locationDialog } = await import('./location.js');
    const r = await locationDialog({ api, ids });
    return r.kind === 'cancelled' ? undefined : { changed: ids };
  },
});

registerBulkAction({
  id: 'map.clearLocation',
  group: 'location',
  order: 11,
  label: 'location.bulkClear',
  icon: 'map',
  available: inLibrary,
  async run({ ids, api }) {
    const { clearLocation } = await import('./location.js');
    return (await clearLocation(api, ids)) ? { changed: ids } : undefined;
  },
});

registerViewerSlot('map', ({ item, detail, api, scope, refresh }) => {
  const loc = detail?.location;
  const editor = hasRole('editor') && !detail?.trashed_at;
  const client = api ?? unboundApi;
  const box = h('div', { class: 'viewer-minimap', dataset: { slot: 'map' } });
  const place = detail?.place ? h('p', { class: 'small' }, detail.place.name, detail.place.country ? `, ${detail.place.country}` : '') : null;
  const coords = h('p', { class: 'muted small mono', dataset: { testid: 'minimap-coords' } });
  const actions = h('div', { class: 'row' });

  const openDialog = async () => {
    const { locationDialog } = await import('./location.js');
    const r = await locationDialog({ api: client, ids: [item.id], initial: loc ?? null });
    if (r.kind !== 'cancelled') refresh?.();
  };
  const clear = async () => {
    const { clearLocation } = await import('./location.js');
    if (await clearLocation(client, [item.id])) refresh?.();
  };

  if (loc) {
    const mapEl = h('div', { class: 'minimap', role: 'img', 'aria-label': t('location.minimap') });
    box.append(mapEl);
    const z = 13;
    actions.append(h('a', { class: 'button', href: `/map?c=${loc.lat},${loc.lon}&z=${z}`, dataset: { action: 'open-map' } }, t('location.openMap')));
    if (editor) {
      actions.append(
        h('button', { type: 'button', dataset: { action: 'edit-location' }, on: { click: openDialog } }, t('location.edit')),
        h('button', { type: 'button', class: 'danger', dataset: { action: 'clear-location' }, on: { click: clear } }, t('location.clear')));
    }
    let map = null;
    let alive = true;
    scope.add(() => {
      alive = false;
      map?.remove();
    });
    (async () => {
      const [{ createMap, pinIcon }, { formatCoords }] = await Promise.all([import('./leaflet.js'), import('./location.js')]);
      coords.textContent = formatCoords(loc);
      // Wait until the slot is in the document and has a size.
      await new Promise((resolve) => {
        const ro = new ResizeObserver(() => {
          if (mapEl.clientWidth && mapEl.clientHeight) {
            ro.disconnect();
            resolve();
          }
        });
        ro.observe(mapEl);
        scope.add(() => ro.disconnect());
      });
      if (!alive) return;
      const made = await createMap(client, mapEl, {
        zoomControl: false, placesAttribution: false,
        map: { dragging: false, scrollWheelZoom: false, doubleClickZoom: false, boxZoom: false, keyboard: false, touchZoom: false },
      });
      if (!alive) {
        made.map.remove();
        return;
      }
      map = made.map;
      map.setView([loc.lat, loc.lon], z);
      made.L.marker([loc.lat, loc.lon], { icon: pinIcon(made.L), keyboard: false, interactive: false }).addTo(map);
      mapEl.dataset.ready = 'true';
    })().catch((e) => {
      if (e?.name !== 'AbortError') console.error('minimap failed', e);
    });
  } else {
    box.append(h('p', { class: 'muted small' }, t('location.none')));
    if (editor) actions.append(h('button', { type: 'button', dataset: { action: 'set-location' }, on: { click: openDialog } }, t('location.set')));
  }
  box.append(place, coords, actions);
  return box;
});
