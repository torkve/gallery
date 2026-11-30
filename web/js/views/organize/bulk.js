// 8c's bulk-bar actions and viewer hooks, registered with the media package's
// registries (js/media/extensions.js). Imported by js/views/organize/boot.js at
// start-up (so they are present in every grid, including the timeline) and by the
// 8c views themselves.
//
// Bulk: tags (editor with tri-state for mixed selections), move to event / new
// event / remove from event, split the current event, set the event cover, export
// as zip. Viewer: editable tag chips and event slot, "set as event cover".

import { hasRole } from '../../core/session.js';
import { registerBulkAction, registerMediaDrag, registerViewerAction, registerViewerSlot } from '../../media/extensions.js';
import { setMediaDrag } from './dnd.js';
import { createEventFrom, idsFrom, moveToEvent, removeFromEvent, setCover, splitEvent } from '../events/actions.js';
import { openTagEditor } from '../tags/editor.js';
import { exportDialog } from './export.js';
import { eventSlot, tagsSlot } from './viewer-slots.js';
import './strings.js';

const inLibrary = ({ context }) => context !== 'trash';
const eventOf = (source) => {
  const v = source?.filters?.event;
  return v === undefined || v === null || v === '' ? null : Number(v);
};

registerBulkAction({
  id: 'tags.edit',
  group: 'organize',
  role: 'editor', // (also the registry default; explicit for readers)
  order: 10,
  label: 'tags.bulk.edit',
  icon: 'tags',
  available: inLibrary,
  async run({ ids, api }) {
    const changedIds = await openTagEditor({ api, ids });
    return changedIds ? { changed: ids } : undefined;
  },
});

registerBulkAction({
  id: 'events.move',
  group: 'organize',
  role: 'editor', // (also the registry default; explicit for readers)
  order: 20,
  label: 'events.bulk.move',
  icon: 'events',
  available: inLibrary,
  async run({ ids, api, source }) {
    const current = eventOf(source);
    const r = await moveToEvent(api, ids, { exclude: current ? [current] : [] });
    if (!r) return undefined;
    return current && r.event.id !== current ? { removed: ids } : { changed: ids };
  },
});

registerBulkAction({
  id: 'events.create',
  group: 'organize',
  role: 'editor', // (also the registry default; explicit for readers)
  order: 21,
  label: 'events.bulk.create',
  icon: 'plus',
  available: ({ context, source }) => inLibrary({ context }) && !eventOf(source),
  async run({ ids, api }) {
    const ev = await createEventFrom(api, ids);
    return ev ? { changed: ids } : undefined;
  },
});

registerBulkAction({
  id: 'events.splitSelected',
  group: 'organize',
  role: 'editor', // (also the registry default; explicit for readers)
  order: 22,
  label: 'events.bulk.splitSelected',
  icon: 'plus',
  available: ({ context, source }) => inLibrary({ context }) && !!eventOf(source),
  async run({ ids, api, source }) {
    const ev = await splitEvent(api, eventOf(source), ids);
    return ev ? { removed: ids } : undefined;
  },
});

registerBulkAction({
  id: 'events.splitHere',
  group: 'organize',
  role: 'editor', // (also the registry default; explicit for readers)
  order: 23,
  label: 'events.bulk.splitHere',
  available: ({ context, source, selection }) => inLibrary({ context }) && !!eventOf(source) && selection?.size === 1,
  async run({ ids, api, source }) {
    const eventId = eventOf(source);
    const moving = await idsFrom(api, eventId, ids[0]);
    const ev = await splitEvent(api, eventId, moving);
    return ev ? { removed: moving } : undefined;
  },
});

registerBulkAction({
  id: 'events.cover',
  group: 'organize',
  role: 'editor', // (also the registry default; explicit for readers)
  order: 24,
  label: 'events.bulk.cover',
  available: ({ context, source, selection }) => inLibrary({ context }) && !!eventOf(source) && selection?.size === 1,
  async run({ ids, api, source }) {
    await setCover(api, eventOf(source), ids[0]);
    return undefined;
  },
});

registerBulkAction({
  id: 'events.remove',
  group: 'organize',
  role: 'editor', // (also the registry default; explicit for readers)
  order: 25,
  label: 'events.bulk.remove',
  available: inLibrary,
  async run({ ids, api, source }) {
    await removeFromEvent(api, ids);
    return eventOf(source) ? { removed: ids } : { changed: ids };
  },
});

registerBulkAction({
  id: 'export.zip',
  group: 'file',
  order: 20,
  label: 'export.bulk',
  icon: 'download',
  role: 'viewer',
  available: inLibrary,
  async run({ ids, api }) {
    await exportDialog({ api, ids });
    return undefined;
  },
});

registerViewerAction({
  id: 'events.cover',
  label: 'events.viewer.cover',
  icon: 'events',
  order: 60,
  role: 'editor',
  available: ({ detail, item }) => !!(detail?.event?.id ?? item?.event_id),
  async run({ item, detail, api }) {
    await setCover(api, detail?.event?.id ?? item.event_id, item.id);
  },
});

registerViewerSlot('tags', tagsSlot);
registerViewerSlot('event', eventSlot);

// Grid tiles drag the selection onto event cards, tag rows and the sidebar.
registerMediaDrag({
  enabled: ({ context } = {}) => hasRole('editor') && context !== 'trash',
  start: ({ ids, dataTransfer }) => setMediaDrag(dataTransfer, ids),
});
