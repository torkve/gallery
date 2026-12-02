// The map's filters: the timeline's /media filters (same names, from the URL) and
// a small filter bar for the common ones; other active filters show as chips.

import { h, uid } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { hasRole } from '../../core/session.js';
import { originLabel, parseOriginValue } from '../../media/origin.js';
import './strings.js';

/** URL keys that are /media filters on the map (bbox/place are the map's own). */
export const FILTER_KEYS = ['event', 'tag', 'person', 'rating_min', 'flagged', 'kind', 'from', 'to', 'q', 'search', 'hidden', 'roll', 'origin', 'origin_device'];

const DAY = /^\d{4}-\d{2}-\d{2}$/;

/** A day "YYYY-MM-DD" (local) → RFC 3339 UTC of its start; other values pass through. */
export function dayToInstant(v, end = false) {
  if (!DAY.test(v)) return v;
  const [y, m, d] = v.split('-').map(Number);
  const dt = new Date(y, m - 1, d + (end ? 1 : 0));
  return dt.toISOString().replace(/\.\d{3}Z$/, 'Z');
}

/** URL query → API filters ({} when none). `hidden` only for administrators (the
 * server refuses it to anybody else; a stale URL must not break the map). */
export function apiFilters(query) {
  const out = {};
  for (const k of FILTER_KEYS) {
    const v = query.get(k);
    if (v === null || v === '') continue;
    if (k === 'hidden' && !hasRole('admin')) continue;
    if (k === 'from') out[k] = dayToInstant(v);
    else if (k === 'to') out[k] = dayToInstant(v, true);
    else out[k] = v;
  }
  // One consistent origin pair, as on the timeline: a phone id implies `device`, and
  // anything invalid is dropped (the server refuses a mismatched pair).
  let origin = parseOriginValue(`device:${out.origin_device}`);
  if (!origin.origin) origin = parseOriginValue(out.origin);
  delete out.origin;
  delete out.origin_device;
  Object.assign(out, origin);
  return out;
}

/** The filter part of a URL query, as a URLSearchParams. */
export function filterParams(query) {
  const p = new URLSearchParams();
  for (const k of FILTER_KEYS) {
    const v = query.get(k);
    if (v !== null && v !== '') p.set(k, v);
  }
  return p;
}

const CHIP_KEYS = { tag: 'map.filter.tag', event: 'map.filter.event', person: 'map.filter.person', search: 'map.filter.search', roll: 'map.filter.roll' };

/**
 * The filter bar. `onChange(params)` receives the new filter URLSearchParams.
 */
export function filterBar(query, onChange) {
  const cur = filterParams(query);
  const set = (k, v) => {
    const p = filterParams(query);
    if (v === null || v === '' || v === false) p.delete(k);
    else p.set(k, String(v));
    onChange(p);
  };
  const remove = (keys) => {
    const p = filterParams(query);
    for (const k of [keys].flat()) p.delete(k);
    onChange(p);
  };
  const ratingId = uid('f-rating');
  const rating = h('select', { id: ratingId, name: 'rating_min', on: { change: () => set('rating_min', rating.value) } },
    h('option', { value: '' }, t('map.filter.ratingAny')),
    [1, 2, 3, 4, 5].map((n) => h('option', { value: String(n), selected: cur.get('rating_min') === String(n) }, t('map.filter.ratingMin', { stars: '★'.repeat(n) }))));
  const kindId = uid('f-kind');
  const kind = h('select', { id: kindId, name: 'kind', on: { change: () => set('kind', kind.value) } },
    h('option', { value: '' }, t('map.filter.kindAny')),
    ['photo', 'video', 'raw'].map((k) => h('option', { value: k, selected: cur.get('kind') === k }, t(`map.filter.${k}`))));
  const flaggedId = uid('f-flagged');
  const flagged = h('input', { type: 'checkbox', id: flaggedId, name: 'flagged', checked: cur.get('flagged') === 'true', on: { change: () => set('flagged', flagged.checked ? 'true' : null) } });
  const fromId = uid('f-from');
  const from = h('input', { type: 'date', id: fromId, name: 'from', value: DAY.test(cur.get('from') ?? '') ? cur.get('from') : '', on: { change: () => set('from', from.value) } });
  const toId = uid('f-to');
  const to = h('input', { type: 'date', id: toId, name: 'to', value: DAY.test(cur.get('to') ?? '') ? cur.get('to') : '', on: { change: () => set('to', to.value) } });
  // Hidden items exist only for administrators: '' leaves them out, `true` includes them.
  const hiddenId = uid('f-hidden');
  const hidden = hasRole('admin')
    ? h('select', { id: hiddenId, name: 'hidden', dataset: { testid: 'filter-hidden' }, on: { change: () => set('hidden', hidden.value) } },
      h('option', { value: '' }, t('map.filter.hiddenExclude')),
      ['true', 'only'].map((v) => h('option', { value: v, selected: cur.get('hidden') === v }, t(`map.filter.hidden.${v}`))))
    : null;

  const chips = [];
  for (const [k, key] of Object.entries(CHIP_KEYS)) {
    const v = cur.get(k);
    if (v) chips.push([k, t(key, { id: v })]);
  }
  if (cur.get('q')) chips.push(['q', t('map.filter.q', { q: cur.get('q') })]);
  // One chip for the origin pair (origin_device implies origin=device).
  // Built from the pair as it is sent (see apiFilters), so the chip names the filter that
  // is really applied; removing it always drops both URL parameters.
  const origin = apiFilters(cur);
  if (origin.origin_device) chips.push([['origin', 'origin_device'], t('map.filter.originDevice', { id: origin.origin_device })]);
  else if (origin.origin) chips.push([['origin', 'origin_device'], t('map.filter.origin', { v: originLabel(origin.origin) })]);

  return h('div', { class: 'map-filters', role: 'group', 'aria-label': t('map.filters') },
    h('label', { class: 'visually-hidden', for: ratingId }, t('map.filter.rating')), rating,
    h('label', { class: 'visually-hidden', for: kindId }, t('map.filter.kind')), kind,
    h('span', { class: 'field-inline' }, flagged, h('label', { for: flaggedId }, t('map.filter.flagged'))),
    h('span', { class: 'field-inline' }, h('label', { for: fromId }, t('map.filter.from')), from),
    h('span', { class: 'field-inline' }, h('label', { for: toId }, t('map.filter.to')), to),
    hidden ? [h('label', { class: 'visually-hidden', for: hiddenId }, t('map.filter.hidden')), hidden] : null,
    chips.map(([k, label]) => h('span', { class: 'chip map-chip' }, label,
      h('button', { type: 'button', class: 'icon-button chip-remove', 'aria-label': t('map.filter.remove', { name: label }), on: { click: () => remove(k) } }, '×'))),
    cur.toString() ? h('button', { type: 'button', class: 'link-button', dataset: { action: 'clear-filters' }, on: { click: () => onChange(new URLSearchParams()) } }, t('map.filter.clear')) : null);
}
