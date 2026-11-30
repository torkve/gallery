// /map/media?bbox=…|place=… (+ the timeline's filters) — the shared media grid of a
// map area or a place.

import { h } from '../../core/dom.js';
import { getLang, t } from '../../core/i18n.js';
import { createMediaGrid } from '../../media/grid.js';
import { apiFilters, filterParams } from './filters.js';
import { parseBbox } from './leaflet.js';
import { mapTabs, mapUrl } from './view.js';
import './strings.js';

export function placeName(p) {
  return p?.names?.[getLang()] ?? p?.name ?? '';
}

export default async function MapAreaView(ctx) {
  const bbox = parseBbox(ctx.query.get('bbox')) ? ctx.query.get('bbox') : null;
  const placeId = Number(ctx.query.get('place')) || null;
  const place = placeId ? await ctx.api.get(`/places/${placeId}`) : null;
  const filters = filterParams(ctx.query);
  const query = { ...apiFilters(ctx.query) };
  if (bbox) query.bbox = bbox;
  if (placeId) query.place = placeId;
  const grid = createMediaGrid(ctx, { query, group: 'day', empty: t('map.area.empty') });
  await grid.ready;

  const back = place
    ? mapUrl({ center: [place.lat, place.lon], z: place.level === 'country' ? 5 : place.level === 'admin1' ? 7 : 11 }, filters)
    : mapUrl({ bbox }, filters);
  const title = place ? t('map.area.place', { name: placeName(place) }) : t('map.area.title');
  const el = h('section', { class: 'view view-wide view-map-area' },
    h('div', { class: 'view-header' }, h('h1', null, title),
      h('div', { class: 'actions' }, h('a', { class: 'button', href: back, dataset: { action: 'back-to-map' } }, t('map.area.backToMap')))),
    mapTabs(ctx.path),
    grid.el);
  return { el, title, destroy: grid.destroy, update: (c) => grid.update(c) };
}
