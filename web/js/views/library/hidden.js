// Hidden: items hidden from the timeline (unhide from the bulk bar).

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { libraryView } from './common.js';
import './strings.js';

export default function HiddenView(ctx) {
  return libraryView(ctx, {
    title: t('library.hidden.title'),
    viewClass: 'view-hidden',
    query: { hidden: 'only' },
    intro: h('p', { class: 'muted' }, t('library.hidden.intro')),
    grid: {
      group: 'day',
      scrubber: true,
      bulkContext: 'hidden',
      empty: t('library.empty.hidden'),
    },
  });
}
