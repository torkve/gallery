// Event operations shared by the events list, the event view, the bulk bar and the
// viewer (DESIGN.md §7.2: create from selection, rename, comment, merge, split, set
// primary, delete). Each resolves to the server's answer, or null when the user
// cancelled, and announces the change on the bus (`events:changed`).

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { navigate } from '../../core/router.js';
import { bus } from '../../core/store.js';
import { confirmDialog, openDialog, promptDialog } from '../../core/ui/dialog.js';
import { field } from '../../core/ui/form.js';
import { toast } from '../../core/ui/toast.js';
import { eventLabel, pickEvent } from '../organize/pickers.js';
import './strings.js';

function changed(detail) {
  bus.emit('events:changed', detail);
}

/** Opens a toast with an "Open" action for an event. */
export function toastEvent(message, ev) {
  toast(message, { type: 'success', action: ev?.id ? { label: t('events.open'), run: () => navigate(`/events/${ev.id}`) } : undefined });
}

export async function renameEvent(api, ev) {
  const name = await promptDialog({ title: t('events.rename.title'), label: t('events.rename.label'), value: ev.name ?? '', required: false, maxLength: 200, confirm: t('common.save'), hint: t('events.rename.hint') });
  if (name === null) return null;
  const out = await api.patch(`/events/${ev.id}`, { name: name || null });
  changed({ id: ev.id });
  return out;
}

export async function editComment(api, ev) {
  let area;
  const d = openDialog({
    title: t('events.comment.title'),
    content: () => {
      const f = field({ label: t('events.comment.label'), name: 'comment', type: 'textarea', value: ev.comment ?? '', attrs: { rows: 5, maxlength: 4000 } });
      area = f.input;
      return h('div', { class: 'form' }, f.el);
    },
    actions: [
      { label: t('common.cancel'), value: null },
      { label: t('common.save'), primary: true, value: 'save' },
    ],
  });
  if ((await d.result) !== 'save') return null;
  const text = area.value.trim();
  const out = await api.patch(`/events/${ev.id}`, { comment: text || null });
  changed({ id: ev.id });
  return out;
}

/** Asks which event survives and merges `events` (≥ 2) into it. */
export async function mergeEvents(api, events) {
  if (events.length < 2) return null;
  let into = events[0].id;
  const d = openDialog({
    title: t('events.merge.title', { count: events.length }),
    content: () => h('fieldset', { class: 'stack merge-choice' },
      h('legend', null, t('events.merge.keep')),
      events.map((ev, i) => h('label', { class: 'field-inline' },
        h('input', { type: 'radio', name: 'into', value: String(ev.id), checked: i === 0, on: { change: () => { into = ev.id; } } }),
        h('span', null, eventLabel(ev), h('span', { class: 'muted small' }, ` · ${t('events.count.items', { count: ev.media_count })}`)))),
      h('p', { class: 'muted small' }, t('events.merge.hint'))),
    actions: [
      { label: t('common.cancel'), value: null },
      { label: t('events.merge.confirm'), primary: true, value: 'merge' },
    ],
  });
  if ((await d.result) !== 'merge') return null;
  const out = await api.post('/events/merge', { events: events.map((e) => e.id), into });
  changed({ merged: events.map((e) => e.id), into });
  bus.emit('media:changed', { ids: [] });
  return out;
}

export async function deleteEvent(api, ev) {
  const ok = await confirmDialog({
    title: t('events.delete.title'),
    message: t('events.delete.message', { name: eventLabel(ev), count: ev.media_count }),
    confirm: t('common.delete'),
    danger: true,
  });
  if (!ok) return null;
  await api.del(`/events/${ev.id}`);
  changed({ deleted: ev.id });
  bus.emit('media:changed', { ids: [] });
  return true;
}

/** Creates an event from media ids (asks for a name; empty = unnamed). */
export async function createEventFrom(api, ids) {
  const name = await promptDialog({ title: t('events.create.title', { count: ids.length }), label: t('events.rename.label'), required: false, maxLength: 200, confirm: t('events.create.confirm'), hint: t('events.create.hint') });
  if (name === null) return null;
  const ev = await api.post('/events', { name: name || null, media: ids });
  changed({ created: ev.id });
  bus.emit('media:changed', { ids });
  toastEvent(t('events.create.done', { count: ids.length }), ev);
  return ev;
}

/**
 * Moves media into an event chosen in a picker (or a new one).
 * Returns { event, created } or null.
 */
export async function moveToEvent(api, ids, { exclude = [] } = {}) {
  const choice = await pickEvent({ api, title: t('events.move.title', { count: ids.length }), allowNew: true, exclude });
  if (!choice) return null;
  if (choice.create) {
    const ev = await api.post('/events', { name: choice.name || null, media: ids });
    changed({ created: ev.id });
    bus.emit('media:changed', { ids });
    toastEvent(t('events.create.done', { count: ids.length }), ev);
    return { event: ev, created: true };
  }
  return moveToEventId(api, ids, choice.event ?? { id: choice.id, name: choice.name });
}

/** Moves media into a known event. */
export async function moveToEventId(api, ids, ev) {
  await api.post('/media/bulk', { media: ids, op: 'set_event', args: { event: ev.id } });
  changed({ id: ev.id });
  bus.emit('media:changed', { ids });
  toastEvent(t('events.move.done', { count: ids.length, name: eventLabel(ev) }), ev);
  return { event: ev, created: false };
}

export async function removeFromEvent(api, ids) {
  await api.post('/media/bulk', { media: ids, op: 'set_event', args: { event: null } });
  changed({});
  bus.emit('media:changed', { ids });
  toast(t('events.remove.done', { count: ids.length }), { type: 'success' });
  return true;
}

/** Moves `ids` (members of `eventId`) into a new event. */
export async function splitEvent(api, eventId, ids) {
  const name = await promptDialog({ title: t('events.split.title', { count: ids.length }), label: t('events.split.name'), required: false, maxLength: 200, confirm: t('events.split.confirm'), hint: t('events.split.hint') });
  if (name === null) return null;
  const ev = await api.post(`/events/${eventId}/split`, { media: ids, name: name || null });
  changed({ id: eventId, created: ev.id });
  bus.emit('media:changed', { ids });
  toastEvent(t('events.split.done', { count: ids.length }), ev);
  return ev;
}

/**
 * The ids of `eventId` from `mediaId` on, in capture order (the "split here" set):
 * the chosen item and everything taken after it.
 */
export async function idsFrom(api, eventId, mediaId) {
  const ids = [];
  let found = false;
  for await (const items of api.pages('/media', { query: { event: eventId, sort: 'taken', order: 'asc', limit: 500 } })) {
    for (const it of items) {
      if (it.id === mediaId) found = true;
      if (found) ids.push(it.id);
    }
  }
  return found ? ids : [mediaId];
}

export async function setCover(api, eventId, mediaId) {
  const ev = await api.post(`/events/${eventId}/primary`, { media_id: mediaId });
  changed({ id: eventId });
  toast(t('events.cover.done'), { type: 'success' });
  return ev;
}
