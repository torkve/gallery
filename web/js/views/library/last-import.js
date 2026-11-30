// Last import: the items of the newest import roll (`GET /rolls`), with a picker
// for earlier rolls (?roll=<id>).

import { h } from '../../core/dom.js';
import { formatDateTime, formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { libraryView, querySelect, setParam } from './common.js';
import './strings.js';

function rollLabel(r) {
  return t('library.roll.label', { when: formatDateTime(r.started_at), source: t(`library.roll.source.${r.source}`), count: r.media_count, n: formatNumber(r.media_count) });
}

export default async function LastImportView(ctx) {
  const page = await ctx.api.get('/rolls', { query: { limit: 50 } });
  const rolls = page.items ?? [];
  const wanted = ctx.query.get('roll');
  const roll = (wanted && rolls.find((r) => String(r.id) === wanted)) || (wanted && /^\d+$/.test(wanted) ? { id: Number(wanted), started_at: null, source: 'other', media_count: 0 } : rolls[0]);
  if (!roll) {
    return h('section', { class: 'view view-last-import' },
      h('div', { class: 'view-header' }, h('h1', null, t('nav.lastImport'))),
      h('p', { class: 'notice', dataset: { testid: 'no-rolls' } }, t('library.empty.rolls')));
  }
  const tools = rolls.length > 1
    ? [querySelect(ctx, {
      name: 'roll',
      label: t('library.roll.pick'),
      value: roll.id,
      options: rolls.map((r) => ({ value: r.id, label: rollLabel(r) })),
      onChange: (v) => setParam(ctx, 'roll', String(v) === String(rolls[0].id) ? '' : v),
    })]
    : [];
  return libraryView(ctx, {
    title: t('nav.lastImport'),
    viewClass: 'view-last-import',
    query: { roll: roll.id },
    tools,
    intro: roll.started_at ? h('p', { class: 'muted', dataset: { testid: 'roll-info' } }, rollLabel(roll)) : null,
    grid: { group: 'day', scrubber: false, empty: t('library.empty.roll') },
  });
}
