// Missing files: items whose master file is no longer on disk (Shotwell's "Missing
// Files"). Remove them from the library with the bulk bar ("Remove from library").

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { libraryView } from './common.js';
import './strings.js';

export default function MissingView(ctx) {
  return libraryView(ctx, {
    title: t('nav.missing'),
    viewClass: 'view-missing',
    query: { offline: true },
    intro: h('p', { class: 'muted' }, t('library.missing.intro')),
    grid: { group: 'day', scrubber: false, empty: t('library.empty.missing') },
  });
}
