// /map/places — the places browser: countries → regions → cities, with counts,
// links to their photos (the shared grid) and to the map.

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { placeName } from './area.js';
import { mapConfig } from './leaflet.js';
import { mapTabs, mapUrl } from './view.js';
import './strings.js';

const ZOOM = { country: 5, admin1: 7, city: 11 };

export default async function PlacesView(ctx) {
  const id = ctx.params.id ? Number(ctx.params.id) : null;
  const place = id ? await ctx.api.get(`/places/${id}`) : null;
  const items = [];
  const query = id ? { parent: id, limit: 500 } : { level: 'country', limit: 500 };
  for await (const page of ctx.api.pages('/places', { query })) items.push(...page);
  const config = await mapConfig(ctx.api).catch(() => null);

  // Breadcrumb: walk the parents.
  const crumbs = [];
  let p = place;
  while (p?.parent) {
    p = await ctx.api.get(`/places/${p.parent}`);
    crumbs.unshift(p);
  }

  const row = (x) => h('li', { class: 'place-row', dataset: { placeId: x.id, level: x.level } },
    x.level === 'city'
      ? h('span', { class: 'place-name' }, placeName(x))
      : h('a', { class: 'place-name', href: `/map/places/${x.id}` }, placeName(x)),
    h('span', { class: 'muted small place-level' }, t(`places.level.${x.level}`)),
    h('span', { class: 'place-count' }, t('places.count', { count: x.media_count })),
    h('span', { class: 'row place-actions' },
      h('a', { href: `/map/media?place=${x.id}`, dataset: { action: 'place-photos' } }, t('places.showPhotos')),
      h('a', { href: mapUrl({ center: [x.lat, x.lon], z: ZOOM[x.level] ?? 9 }), dataset: { action: 'place-map' } }, t('places.showOnMap'))));

  const title = place ? placeName(place) : t('places.title');
  const el = h('section', { class: 'view view-places' },
    h('div', { class: 'view-header' }, h('h1', null, title),
      place ? h('span', { class: 'muted' }, `${t(`places.level.${place.level}`)} · ${t('places.count', { count: place.media_count })}`) : null),
    mapTabs(ctx.path),
    h('nav', { class: 'breadcrumbs small', 'aria-label': t('places.title') },
      h('ol', null,
        h('li', null, place ? h('a', { href: '/map/places' }, t('places.all')) : h('span', { 'aria-current': 'page' }, t('places.all'))),
        crumbs.map((c) => h('li', null, h('a', { href: `/map/places/${c.id}` }, placeName(c)))),
        place ? h('li', null, h('span', { 'aria-current': 'page' }, placeName(place))) : null)),
    place ? h('p', { class: 'row' },
      h('a', { class: 'button', href: `/map/media?place=${place.id}` }, t('places.showPhotos')),
      h('a', { class: 'button', href: mapUrl({ center: [place.lat, place.lon], z: ZOOM[place.level] ?? 9 }) }, t('places.showOnMap'))) : null,
    items.length
      ? h('ul', { class: 'place-list card', dataset: { testid: 'places' } }, items.map(row))
      : h('p', { class: 'muted' }, t('places.empty')),
    config?.places_attribution ? h('p', { class: 'muted small' }, `${t('places.attribution')}: ${config.places_attribution}`) : null);
  return { el, title };
}
