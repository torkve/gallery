// Timeline: every item, newest first, grouped by day, with the month scrubber.
// Sort order and filters live in the URL: ?sort=&order=&kind=&rating=&flagged=
// (and &hidden=true|only for administrators), &origin=&origin_device=.

import { h } from '../../core/dom.js';
import { formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { hasRole } from '../../core/session.js';
import { originLabel, originValue, parseOriginValue } from '../../media/origin.js';
import { filtersOf } from '../../media/source.js';
import { libraryView, querySelect, setParam } from './common.js';
import './strings.js';

const SORTS = ['taken', 'imported', 'title', 'rating', 'file_name'];
const KINDS = ['photo', 'video', 'raw'];
const HIDDEN = ['true', 'only'];

/** Parses the timeline filters from the URL (invalid values are ignored). */
export function timelineQuery(q) {
  const out = {};
  const sort = q.get('sort');
  if (SORTS.includes(sort)) out.sort = sort;
  const order = q.get('order');
  if (order === 'asc' || order === 'desc') out.order = order;
  const kind = q.get('kind');
  if (KINDS.includes(kind)) out.kind = kind;
  const rating = q.get('rating');
  if (rating !== null && /^-?\d$/.test(rating) && Number(rating) >= -1 && Number(rating) <= 5) out.rating_min = Number(rating);
  const flagged = q.get('flagged');
  if (flagged === 'true' || flagged === '1') out.flagged = true;
  for (const k of ['event', 'tag', 'person', 'place', 'roll', 'search']) {
    const v = q.get(k);
    if (v && /^\d+$/.test(v)) out[k] = Number(v);
  }
  // Hidden items exist only for administrators (a stale URL is ignored for others).
  const hidden = q.get('hidden');
  if (HIDDEN.includes(hidden) && hasRole('admin')) out.hidden = hidden;
  // origin_device implies origin=device (any other origin is refused by the server).
  const device = q.get('origin_device');
  const phone = parseOriginValue(`device:${device}`);
  Object.assign(out, phone.origin ? phone : parseOriginValue(q.get('origin')));
  return out;
}

/**
 * The origin filter: a select filled from GET /media/origins (with the other filters,
 * so it lists the alternatives); `device:<id>` stands for origin=device&origin_device=.
 */
function originSelect(ctx, query) {
  const value = originValue(query.origin, query.origin_device);
  const sel = querySelect(ctx, {
    name: 'origin',
    label: t('library.origin'),
    value,
    options: [{ value: '', label: t('library.origin.any') }, ...(value ? [{ value, label: value }] : [])],
    onChange: (v) => {
      const u = new URL(location.href);
      for (const k of ['origin', 'origin_device', 'view']) u.searchParams.delete(k);
      for (const [k, x] of Object.entries(parseOriginValue(v))) u.searchParams.set(k, String(x));
      ctx.navigate(u.pathname + u.search);
    },
  });
  const { origin: _o, origin_device: _d, ...rest } = query;
  ctx.api.get('/media/origins', { query: filtersOf(rest) }).then((res) => {
    const options = [{ value: '', label: t('library.origin.any') }];
    const devices = res.origins.filter((r) => r.origin === 'device');
    const count = (n) => ` (${formatNumber(n)})`;
    for (const r of res.origins) {
      if (r.origin !== 'device') {
        options.push({ value: r.origin, label: originLabel(r.origin) + count(r.count) });
      } else if (r === devices[0]) {
        // Every phone (uploads of phones whose owner was deleted have no device), then
        // each phone.
        options.push({ value: 'device', label: t('media.origin.device') + count(devices.reduce((n, d) => n + d.count, 0)) });
        for (const d of devices.filter((x) => x.device)) {
          options.push({ value: originValue('device', d.device.id), label: originLabel('device', d.device) + count(d.count) });
        }
      }
    }
    // The current value stays choosable even when nothing matches it now.
    if (value && !options.some((o) => o.value === value)) {
      const parsed = parseOriginValue(value);
      options.push({ value, label: parsed.origin_device ? originLabel('device', { name: `#${parsed.origin_device}`, revoked: false }) : originLabel(parsed.origin) });
    }
    sel.replaceChildren(...options.map((o) => h('option', { value: o.value, selected: o.value === value }, o.label)));
  }).catch(() => {
    // Without the list the select keeps "Any origin" (and the current value).
  });
  return sel;
}

export default async function TimelineView(ctx) {
  const query = timelineQuery(ctx.query);
  const sort = query.sort ?? 'taken';
  const order = query.order ?? (sort === 'taken' || sort === 'imported' ? 'desc' : 'asc');
  const tools = [
    querySelect(ctx, {
      name: 'sort',
      label: t('library.sort'),
      value: sort,
      options: SORTS.map((s) => ({ value: s, label: t(`library.sort.${s}`) })),
      onChange: (v) => setParam(ctx, 'sort', v === 'taken' ? '' : v),
    }),
    h('button', {
      type: 'button',
      class: 'icon-button library-order',
      'aria-label': order === 'desc' ? t('library.order.desc') : t('library.order.asc'),
      title: order === 'desc' ? t('library.order.desc') : t('library.order.asc'),
      dataset: { testid: 'filter-order', order },
      on: { click: () => setParam(ctx, 'order', order === 'desc' ? 'asc' : 'desc') },
    }, order === 'desc' ? '↓' : '↑'),
    querySelect(ctx, {
      name: 'kind',
      label: t('library.kind'),
      value: query.kind ?? '',
      options: [{ value: '', label: t('library.kind.all') }, ...KINDS.map((k) => ({ value: k, label: t(`library.kind.${k}`) }))],
    }),
    querySelect(ctx, {
      name: 'rating',
      label: t('library.rating'),
      value: query.rating_min ?? '',
      options: [
        { value: '', label: t('library.rating.any') },
        ...[1, 2, 3, 4, 5].map((r) => ({ value: r, label: t('library.rating.atLeast', { stars: '★'.repeat(r) }) })),
        { value: -1, label: t('library.rating.withRejected') },
      ],
      onChange: (v) => setParam(ctx, 'rating', v),
    }),
    h('label', { class: 'field-inline library-flagged' },
      h('input', {
        type: 'checkbox',
        checked: !!query.flagged,
        dataset: { testid: 'filter-flagged' },
        on: { change: (e) => setParam(ctx, 'flagged', e.currentTarget.checked ? 'true' : '') },
      }),
      h('span', null, t('library.flaggedOnly'))),
    // Hidden items exist only for administrators.
    originSelect(ctx, query),
    hasRole('admin') ? querySelect(ctx, {
      name: 'hidden',
      label: t('library.hiddenFilter'),
      value: query.hidden ?? '',
      options: [{ value: '', label: t('library.hiddenFilter.exclude') }, ...HIDDEN.map((v) => ({ value: v, label: t(`library.hiddenFilter.${v}`) }))],
    }) : null,
    hasRole('admin') ? h('a',{ href: '/hidden', class: 'button library-hidden-link' }, t('library.hidden.link')) : null,
  ];
  return libraryView(ctx, {
    title: t('nav.timeline'),
    viewClass: 'view-timeline',
    query,
    tools,
    grid: { group: 'day', scrubber: true, empty: t('library.empty.timeline') },
  });
}
