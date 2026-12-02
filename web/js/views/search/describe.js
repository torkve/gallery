// A one-line human summary of a SearchQuery ("Rating ≥ 3 and Tag contains “дача”").
// Object references (tags, events, …) are shown by id; the builder shows names.

import { t } from '../../core/i18n.js';
import { originLabel } from '../../media/origin.js';
import './strings.js';

function leaf(q) {
  switch (q.op) {
    case 'text':
      return t('search.describe.text', { field: t(`search.field.${q.field}`), mode: t(`search.mode.${q.mode}`), value: q.mode === 'is_set' || q.mode === 'is_not_set' ? '' : `“${q.value ?? ''}”` }).trim();
    case 'kind': return t(`search.kind.${q.kind}`);
    case 'format': return String(q.format).toUpperCase();
    case 'flagged': return q.value ? t('search.chip.flagged') : t('search.chip.unflagged');
    case 'modified': return q.value ? t('search.describe.modified') : t('search.describe.unmodified');
    case 'modified_by': return `${t(`search.change.${q.change}`)}: ${q.value ? t('search.yes') : t('search.no')}`;
    case 'rating': return `${t('search.op.rating')} ${t(`search.cmpSymbol.${q.cmp}`)} ${t(`search.rating.${q.value < 0 ? 'rejected' : q.value}`)}`;
    case 'taken':
      if (q.cmp === 'unset') return t('search.dateCmp.unset');
      if (q.cmp === 'between') return t('search.describe.between', { a: q.date, b: q.until });
      return `${t('search.op.taken')} ${t(`search.dateCmp.${q.cmp}`)} ${q.date}`;
    case 'tag': return t('search.describe.tag', { id: q.tag });
    case 'untagged': return t('search.op.untagged');
    case 'event': return t('search.describe.event', { id: q.event });
    case 'no_event': return t('search.op.no_event');
    case 'person': return t('search.describe.person', { id: q.person });
    case 'place': return t('search.describe.place', { id: q.place });
    case 'within': return t('search.describe.within', { bbox: q.bbox });
    case 'has_location': return q.value ? t('search.chip.loc') : t('search.adhoc.noLocation');
    case 'roll': return t('search.describe.roll', { id: q.roll });
    case 'origin':
      if (q.device != null) return t('search.describe.originDevice', { id: q.device });
      return t('search.describe.origin', { v: q.origin === 'device' ? t('media.origin.device') : originLabel(q.origin) });
    case 'offline': return q.value ? t('search.describe.offline') : t('search.describe.online');
    case 'folder': {
      const params = { root: q.root, path: q.path ?? '' };
      if (!q.path) return t(q.recursive ? 'search.describe.folderRootAll' : 'search.describe.folderRoot', params);
      return t(q.recursive ? 'search.describe.folderRecursive' : 'search.describe.folder', params);
    }
    default: return q.op;
  }
}

/** Summary text of a query. */
export function describe(q, depth = 0) {
  if (!q) return '';
  if (q.op === 'all' || q.op === 'any') {
    const parts = (q.of ?? []).map((x) => describe(x, depth + 1));
    if (!parts.length) return q.op === 'all' ? t('search.describe.everything') : t('search.describe.nothing');
    const s = parts.join(q.op === 'all' ? t('search.describe.and') : t('search.describe.or'));
    return depth > 0 && parts.length > 1 ? `(${s})` : s;
  }
  if (q.op === 'not') return `${t('search.describe.not')} ${describe(q.of, depth + 1)}`;
  return leaf(q);
}
