// The "No event" bucket (/events/none): the grid of `/media?query={"op":"no_event"}`.

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { createMediaGrid } from '../../media/grid.js';
import '../organize/bulk.js';
import './strings.js';

const NO_EVENT_QUERY = JSON.stringify({ op: 'no_event' });

export default async function NoEventView(ctx) {
  const grid = createMediaGrid(ctx, { query: { query: NO_EVENT_QUERY }, group: 'day', empty: t('events.noEvent.empty') });
  await grid.ready;
  const el = h('section', { class: 'view view-event view-no-event' },
    h('div', { class: 'view-header' }, h('h1', null, t('events.noEvent.title'))),
    grid.el);
  return { el, destroy: () => grid.destroy(), update: (c) => grid.update(c) };
}
