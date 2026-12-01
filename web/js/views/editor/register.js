// 8d editor hooks in the shared grid and viewer (js/media/extensions.js): open the
// editor, quick rotate (Shotwell: ] and [ in the viewer), bulk rotate, flip, revert
// to original, auto-enhance and paste of the colour adjustments copied in the
// editor. Loaded at start-up (js/routes.js) so they exist in every grid and viewer.

import { navigate } from '../../core/router.js';
import { t } from '../../core/i18n.js';
import { bus } from '../../core/store.js';
import { confirmDialog } from '../../core/ui/dialog.js';
import { toast } from '../../core/ui/toast.js';
import { registerBulkAction, registerViewerAction } from '../../media/extensions.js';
import { adjustmentsArg, readCopiedAdjustments } from './clipboard.js';
import './strings.js';

/** The editor URL for an item, coming back to the current location. */
export function editorHref(id, tool) {
  const q = new URLSearchParams({ from: location.pathname + location.search });
  if (tool) q.set('tool', tool);
  return `/edit/${id}?${q}`;
}

const isPhoto = ({ item, detail }) => (detail ?? item)?.kind === 'photo' && !(detail ?? item)?.trashed_at;

registerViewerAction({
  id: 'editor.open',
  label: 'editor.open',
  icon: 'edit',
  order: 50,
  role: 'editor',
  shortcut: 'e',
  available: isPhoto,
  run: ({ item }) => navigate(editorHref(item.id)),
});

async function rotate(api, ids, direction) {
  await api.post('/media/bulk', { media: ids, op: 'rotate', args: { direction } });
  bus.emit('media:changed', { ids });
  return { changed: ids };
}

registerViewerAction({
  id: 'editor.rotateCw',
  label: 'editor.rotateRight',
  icon: 'refresh',
  order: 51,
  role: 'editor',
  shortcut: ']',
  available: isPhoto,
  run: async ({ item, api, refresh, viewer }) => {
    await rotate(api, [item.id], 'cw');
    (refresh ?? viewer?.refresh)?.();
  },
});

registerViewerAction({
  id: 'editor.rotateCcw',
  label: 'editor.rotateLeft',
  icon: 'refresh',
  order: 52,
  role: 'editor',
  shortcut: '[',
  available: isPhoto,
  run: async ({ item, api, refresh, viewer }) => {
    await rotate(api, [item.id], 'ccw');
    (refresh ?? viewer?.refresh)?.();
  },
});

registerBulkAction({
  id: 'editor.rotateCw',
  group: 'file',
  order: 40,
  label: 'editor.rotateRight',
  icon: 'refresh',
  available: ({ context }) => context !== 'trash',
  run: ({ ids, api }) => rotate(api, ids, 'cw'),
});

registerBulkAction({
  id: 'editor.rotateCcw',
  group: 'file',
  order: 41,
  label: 'editor.rotateLeft',
  icon: 'refresh',
  available: ({ context }) => context !== 'trash',
  run: ({ ids, api }) => rotate(api, ids, 'ccw'),
});

async function flip(api, ids, axis) {
  await api.post('/media/bulk', { media: ids, op: 'flip', args: { axis } });
  bus.emit('media:changed', { ids });
  return { changed: ids };
}

registerBulkAction({
  id: 'editor.flipH',
  group: 'file',
  order: 42,
  label: 'editor.flipH',
  icon: 'flipH',
  available: ({ context }) => context !== 'trash',
  run: ({ ids, api }) => flip(api, ids, 'horizontal'),
});

registerBulkAction({
  id: 'editor.flipV',
  group: 'file',
  order: 43,
  label: 'editor.flipV',
  icon: 'flipV',
  available: ({ context }) => context !== 'trash',
  run: ({ ids, api }) => flip(api, ids, 'vertical'),
});

registerBulkAction({
  id: 'editor.revert',
  group: 'file',
  order: 45,
  label: 'editor.revert',
  icon: 'restore',
  available: ({ context }) => context !== 'trash',
  run: async ({ ids, api }) => {
    const ok = await confirmDialog({
      title: t('editor.bulkRevert.title', { count: ids.length }),
      message: t('editor.bulkRevert.message'),
      confirm: t('editor.revert'),
      danger: true,
    });
    if (!ok) return undefined;
    await api.post('/media/bulk', { media: ids, op: 'revert_edits' });
    bus.emit('media:changed', { ids });
    toast(t('editor.bulkRevert.done', { count: ids.length }));
    return { changed: ids };
  },
});

/** " · 2 videos skipped" for the ids a bulk op left out, else ''. */
function skippedNote(res) {
  const n = res?.skipped?.length ?? 0;
  return n ? ` · ${t('editor.bulk.skipped', { count: n })}` : '';
}

registerBulkAction({
  id: 'editor.enhance',
  group: 'file',
  order: 46,
  label: 'editor.bulkEnhance.label',
  icon: 'enhance',
  available: ({ context }) => context !== 'trash',
  run: async ({ ids, api }) => {
    // The server only queues the work; the tiles update from /changes when done.
    const res = await api.post('/media/bulk', { media: ids, op: 'enhance' });
    toast(t('editor.bulkEnhance.queued', { count: res?.affected ?? 0 }) + skippedNote(res));
    return undefined;
  },
});

registerBulkAction({
  id: 'editor.paste',
  group: 'file',
  order: 47,
  label: 'editor.bulkPaste.label',
  icon: 'paste',
  available: ({ context }) => context !== 'trash',
  disabled: () => !readCopiedAdjustments(),
  disabledHint: 'editor.bulkPaste.nothing',
  run: async ({ ids, api }) => {
    const adj = readCopiedAdjustments();
    if (!adj) {
      toast(t('editor.bulkPaste.nothing'));
      return undefined;
    }
    const res = await api.post('/media/bulk', { media: ids, op: 'set_adjustments', args: { adjustments: adjustmentsArg(adj) } });
    const skipped = new Set(res?.skipped ?? []);
    const changed = ids.filter((id) => !skipped.has(id));
    bus.emit('media:changed', { ids: changed });
    toast(t('editor.bulkPaste.done', { count: res?.affected ?? changed.length }) + skippedNote(res));
    return { changed };
  },
});
