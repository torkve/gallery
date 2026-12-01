// Timeline: every item, newest first, grouped by day, with the month scrubber.
// Sort order and filters live in the URL: ?sort=&order=&kind=&rating=&flagged=.

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { hasRole } from '../../core/session.js';
import { libraryView, querySelect, setParam } from './common.js';
import './strings.js';

const SORTS = ['taken', 'imported', 'title', 'rating', 'file_name'];
const KINDS = ['photo', 'video', 'raw'];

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
  return out;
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
    hasRole('admin') ? h('a', { href: '/hidden', class: 'button library-hidden-link' }, t('library.hidden.link')) : null,
  ];
  return libraryView(ctx, {
    title: t('nav.timeline'),
    viewClass: 'view-timeline',
    query,
    tools,
    grid: { group: 'day', scrubber: true, empty: t('library.empty.timeline') },
  });
}
