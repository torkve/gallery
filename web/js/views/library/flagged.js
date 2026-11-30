// Flagged: the items marked with the flag (Shotwell's "Flagged" view).

import { t } from '../../core/i18n.js';
import { libraryView } from './common.js';
import './strings.js';

export default function FlaggedView(ctx) {
  return libraryView(ctx, {
    title: t('nav.flagged'),
    viewClass: 'view-flagged',
    query: { flagged: true },
    grid: { group: 'day', scrubber: true, empty: t('library.empty.flagged') },
  });
}
