// 8d editor hooks in the shared grid and viewer (js/media/extensions.js): open the
// editor, quick rotate (Shotwell: ] and [ in the viewer), bulk rotate. Loaded at
// start-up (js/routes.js) so they exist in every grid and viewer.

import { navigate } from '../../core/router.js';
import { bus } from '../../core/store.js';
import { registerBulkAction, registerViewerAction } from '../../media/extensions.js';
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
