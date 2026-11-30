// Trash: trashed items with restore and (admin) permanent deletion. Purging needs a
// recent re-authentication; the API layer runs that prompt and retries.

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { hasRole } from '../../core/session.js';
import { confirmDialog } from '../../core/ui/dialog.js';
import { withBusy } from '../../core/ui/form.js';
import { toast, toastError } from '../../core/ui/toast.js';
import * as actions from '../../media/actions.js';
import { MAX_SELECTION } from '../../media/selection.js';
import { libraryView } from './common.js';
import './strings.js';

export default async function TrashView(ctx) {
  let view = null;
  const empty = h('button', {
    type: 'button',
    class: 'danger',
    dataset: { action: 'empty-trash' },
    hidden: !hasRole('admin'),
    on: { click: () => withBusy(empty, emptyTrash) },
  }, t('library.trash.empty'));

  async function emptyTrash() {
    const total = view.grid.source.total;
    if (!total) return;
    const ok = await confirmDialog({
      title: t('library.trash.emptyTitle'),
      message: t('library.trash.emptyMessage', { count: total }),
      confirm: t('library.trash.emptyConfirm'),
      danger: true,
    });
    if (!ok) return;
    let purged = 0;
    try {
      // The bulk limit is 10 000 ids per call; repeat until the trash is empty.
      for (let round = 0; round < 1000; round++) {
        const { ids } = await view.grid.source.allIds(MAX_SELECTION, ctx.signal);
        if (!ids.length) break;
        await actions.purge(ctx.api, ids);
        purged += ids.length;
        if (ids.length < MAX_SELECTION) break;
      }
      toast(t('media.purge.done', { count: purged }));
    } catch (e) {
      toastError(e);
    } finally {
      view.grid.selection.clear();
      view.grid.refresh();
    }
  }

  view = await libraryView(ctx, {
    title: t('nav.trash'),
    viewClass: 'view-trash',
    query: { trash: true },
    tools: [empty],
    intro: h('p', { class: 'muted' }, t('library.trash.intro')),
    grid: { group: 'day', scrubber: false, bulkContext: 'trash', empty: t('library.empty.trash') },
  });
  return view;
}
