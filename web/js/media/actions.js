// Media mutations shared by the grid's bulk bar and the viewer, and the built-in
// bulk actions (registered through extensions.js like everyone else's).
//
// Every helper resolves to `{ changed?: ids, removed?: ids, patch?: {...} }` — the
// grid applies `patch` to loaded summaries of `changed`, drops `removed`, and the
// helpers emit `media:changed` on the bus for other views.

import { h, uid } from '../core/dom.js';
import { t } from '../core/i18n.js';
import { bus } from '../core/store.js';
import { hasRole } from '../core/session.js';
import { confirmDialog, openDialog } from '../core/ui/dialog.js';
import { field } from '../core/ui/form.js';
import { API_BASE, apiUrl } from '../core/api.js';
import { toast } from '../core/ui/toast.js';
import { registerBulkAction } from './extensions.js';
import './strings.js';

function changedEvent(ids) {
  bus.emit('media:changed', { ids });
}

/** POST /media/bulk with one op. */
export async function bulkOp(api, ids, op, args) {
  const res = await api.post('/media/bulk', { media: ids, op, args });
  changedEvent(ids);
  return res;
}

export async function setRating(api, ids, rating) {
  await bulkOp(api, ids, 'set_rating', { rating });
  return { changed: ids, patch: { rating } };
}

export async function setFlagged(api, ids, flagged) {
  await bulkOp(api, ids, 'set_flagged', { flagged });
  return { changed: ids, patch: { flagged } };
}

export async function setHidden(api, ids, hidden) {
  await bulkOp(api, ids, 'set_hidden', { hidden });
  return { changed: ids, patch: { hidden } };
}

export async function trash(api, ids) {
  await api.post('/media/trash', { media: ids });
  changedEvent(ids);
  return { changed: ids, patch: { trashed_at: new Date().toISOString() } };
}

export async function restore(api, ids) {
  await api.post('/media/restore', { media: ids });
  changedEvent(ids);
  return { changed: ids, patch: { trashed_at: null } };
}

/** Permanent deletion (admin; the API layer runs the re-auth prompt). */
export async function purge(api, ids) {
  await api.post('/media/purge', { media: ids });
  changedEvent(ids);
  return { removed: ids };
}

/** Single-item PATCH /media/{id}; resolves to the MediaDetail. */
export async function patchMedia(api, id, body) {
  const detail = await api.patch(`/media/${id}`, body);
  changedEvent([id]);
  return detail;
}

/**
 * The files that can be the shown version of an item (MediaDetail.files): the
 * master, edited versions and RAW developments — `PATCH /media/{id}` `current_file`
 * takes their id (`null` = the master).
 */
export function versionFiles(detail) {
  return (detail?.files ?? []).filter((f) => f.role === 'master' || ((f.role === 'edited' || f.role === 'raw_development') && Number.isInteger(f.id)));
}

/** Shows another version of an item; resolves to the MediaDetail. */
export function setCurrentFile(api, id, fileId) {
  return patchMedia(api, id, { current_file: fileId ?? null });
}

/** Download URL of one item (`original` or `current`). */
export function downloadUrl(id, variant = 'original') {
  return apiUrl(`/media/${id}/download`, variant === 'original' ? undefined : { variant });
}

/** Starts the browser download of one item (an <a download> click, no blob). */
export function downloadOne(id, variant = 'original') {
  const a = h('a', { href: downloadUrl(id, variant), download: '', hidden: true, dataset: { native: '' } });
  document.body.append(a);
  a.click();
  a.remove();
}

/** Asks for the variant and downloads one file or a ZIP export of many. */
export async function downloadMany(api, ids) {
  const variant = await choose(t('media.download.title', { count: ids.length }), [
    { value: 'original', label: t('media.download.original') },
    { value: 'current', label: t('media.download.current') },
  ], t('common.download'));
  if (!variant) return {};
  if (ids.length === 1) {
    downloadOne(ids[0], variant);
    return {};
  }
  // A ticket URL the browser streams to disk (no buffering in the page).
  const ticket = await api.post('/export/tickets', { media: ids, options: { variant } });
  followExportTicket(ticket.url);
  toast(t('media.download.started', { count: ids.length }));
  return {};
}

const TICKET_PATH = `${API_BASE}/export/tickets/`;

/** Starts the browser download of an export ticket URL (`POST /export/tickets`). */
export function followExportTicket(url) {
  if (typeof url !== 'string' || !url.startsWith(TICKET_PATH) || !/^[0-9a-f]+$/.test(url.slice(TICKET_PATH.length))) {
    throw new Error(`unexpected export URL ${url}`);
  }
  // apiUrl() so mock mode can map it; `download` keeps the app page in place.
  const a = h('a', { href: apiUrl(url.slice(API_BASE.length)), download: '', hidden: true, dataset: { native: '' } });
  document.body.append(a);
  a.click();
  a.remove();
}

function choose(title, options, confirm) {
  let select;
  const d = openDialog({
    title,
    content: () => {
      const f = field({ label: t('media.download.variant'), name: 'variant', type: 'select', options, value: options[0].value });
      select = f.input;
      return h('div', { class: 'form' }, f.el);
    },
    actions: [
      { label: t('common.cancel'), value: null },
      { label: confirm, primary: true, run: () => { d.close(select.value); return false; } },
    ],
  });
  return d.result;
}

function pad(n) {
  return String(n).padStart(2, '0');
}

/** "YYYY-MM-DDTHH:MM:SS" of a TakenAt (or now). */
function localOf(takenAt) {
  if (takenAt?.local) return takenAt.local.slice(0, 19);
  const d = new Date();
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

/**
 * Dialog for Shotwell's "adjust date and time": either set an exact time or shift
 * by an offset. Resolves to { op: 'set_taken_at', args } | { op: 'shift_taken_at', args } | null.
 */
export function dateTimeDialog({ count, takenAt, mode = 'set' }) {
  let form;
  const d = openDialog({
    title: t('media.date.title', { count }),
    content: () => {
      const radio = (value, label) => {
        const id = uid('date-mode');
        return h('div', { class: 'field-inline' },
          h('input', { type: 'radio', id, name: 'mode', value, checked: mode === value }),
          h('label', { for: id }, label));
      };
      const when = field({ label: t('media.date.when'), name: 'local', type: 'datetime-local', value: localOf(takenAt), attrs: { step: '1' } });
      const offset = field({
        label: t('media.date.offset'),
        name: 'offset',
        type: 'number',
        value: takenAt?.offset_min ?? '',
        hint: t('media.date.offsetHint'),
        attrs: { min: '-840', max: '840', step: '1' },
      });
      const days = field({ label: t('media.date.days'), name: 'days', type: 'number', value: 0, attrs: { step: '1' } });
      const hours = field({ label: t('media.date.hours'), name: 'hours', type: 'number', value: 0, attrs: { step: '1' } });
      const minutes = field({ label: t('media.date.minutes'), name: 'minutes', type: 'number', value: 0, attrs: { step: '1' } });
      const seconds = field({ label: t('media.date.seconds'), name: 'seconds', type: 'number', value: 0, attrs: { step: '1' } });
      const setPart = h('div', { class: 'stack', dataset: { part: 'set' } }, when.el, offset.el);
      const shiftPart = h('div', { class: 'row date-shift', dataset: { part: 'shift' } }, days.el, hours.el, minutes.el, seconds.el);
      const sync = () => {
        const shift = form.elements.mode.value === 'shift';
        setPart.hidden = shift;
        shiftPart.hidden = !shift;
      };
      form = h('form', { class: 'form', on: { change: sync, submit: (e) => { e.preventDefault(); submit(); } } },
        h('div', { class: 'row', role: 'radiogroup', 'aria-label': t('media.date.mode') }, radio('set', t('media.date.modeSet')), radio('shift', t('media.date.modeShift'))),
        setPart, shiftPart);
      queueMicrotask(sync);
      return form;
    },
    actions: [
      { label: t('common.cancel'), value: null },
      { label: t('common.save'), primary: true, run: () => { submit(); return false; } },
    ],
  });
  function submit() {
    if (!form.reportValidity()) return;
    const v = form.elements;
    if (v.mode.value === 'shift') {
      const secs = Number(v.days.value || 0) * 86400 + Number(v.hours.value || 0) * 3600 + Number(v.minutes.value || 0) * 60 + Number(v.seconds.value || 0);
      if (!Number.isFinite(secs) || secs === 0) {
        d.close(null);
        return;
      }
      d.close({ op: 'shift_taken_at', args: { seconds: Math.trunc(secs) } });
    } else {
      let local = v.local.value;
      if (!local) return;
      if (local.length === 16) local += ':00';
      const takenAt = { local: local.slice(0, 19) };
      if (v.offset.value !== '') takenAt.offset_min = Math.trunc(Number(v.offset.value));
      d.close({ op: 'set_taken_at', args: { taken_at: takenAt } });
    }
  }
  return d.result;
}

/** Runs the date dialog and the bulk op; resolves to a grid result. */
export async function adjustDate(api, ids, takenAt) {
  const r = await dateTimeDialog({ count: ids.length, takenAt });
  if (!r) return {};
  await bulkOp(api, ids, r.op, r.args);
  toast(t('media.date.done', { count: ids.length }));
  // Capture times moved: positions in the timeline change.
  return { changed: ids, reload: true };
}

// ---- rating menu items (shared by the bulk bar and the viewer) ---------------

/** Menu items for setting a rating; `run(rating)` is called. */
export function ratingMenuItems(run) {
  const items = [];
  for (let r = 5; r >= 1; r--) items.push({ label: `${'★'.repeat(r)}${'☆'.repeat(5 - r)}  ${t('media.rating.n', { count: r })}`, run: () => run(r) });
  items.push({ label: t('media.rating.none'), run: () => run(0) });
  items.push({ separator: true });
  items.push({ label: t('media.rating.reject'), run: () => run(-1), danger: true });
  return items;
}

// ---- built-in bulk actions ---------------------------------------------------

const inLibrary = ({ context }) => context !== 'trash';

registerBulkAction({
  id: 'media.rate',
  group: 'rate',
  order: 10,
  label: 'media.bulk.rate',
  icon: 'star',
  available: inLibrary,
  menu: ({ ids, api, done }) => ratingMenuItems((r) => done(setRating(api, ids, r))),
  run: () => ({}),
});

registerBulkAction({
  id: 'media.flag',
  group: 'rate',
  order: 20,
  label: 'media.bulk.flag',
  icon: 'flag',
  available: inLibrary,
  menu: ({ ids, api, done }) => [
    { label: t('media.flag.on'), run: () => done(setFlagged(api, ids, true)) },
    { label: t('media.flag.off'), run: () => done(setFlagged(api, ids, false)) },
  ],
  run: () => ({}),
});

registerBulkAction({
  id: 'media.hide',
  group: 'organize',
  order: 10,
  label: 'media.bulk.hide',
  icon: 'eyeOff',
  available: ({ context }) => context === 'library',
  run: async ({ ids, api }) => {
    const r = await setHidden(api, ids, true);
    toast(t('media.hidden.done', { count: ids.length }));
    return r;
  },
});

registerBulkAction({
  id: 'media.unhide',
  group: 'organize',
  order: 11,
  label: 'media.bulk.unhide',
  icon: 'eye',
  available: ({ context }) => context === 'hidden',
  run: ({ ids, api }) => setHidden(api, ids, false),
});

registerBulkAction({
  id: 'media.date',
  group: 'organize',
  order: 30,
  label: 'media.bulk.date',
  icon: 'clock',
  available: inLibrary,
  run: ({ ids, api, source }) => adjustDate(api, ids, ids.length === 1 ? source?.item(ids[0])?.taken_at : null),
});

registerBulkAction({
  id: 'media.download',
  group: 'file',
  order: 10,
  label: 'media.bulk.download',
  icon: 'download',
  role: 'viewer',
  run: ({ ids, api }) => downloadMany(api, ids),
});

registerBulkAction({
  id: 'media.trash',
  group: 'danger',
  order: 10,
  label: 'media.bulk.trash',
  icon: 'trash',
  danger: true,
  available: inLibrary,
  run: async ({ ids, api, undo }) => {
    const r = await trash(api, ids);
    toast(t('media.trash.done', { count: ids.length }), {
      action: { label: t('common.undo'), run: () => restore(api, ids).then((x) => undo?.(x)).catch(() => {}) },
    });
    return r;
  },
});

registerBulkAction({
  id: 'media.restore',
  group: 'danger',
  order: 10,
  label: 'media.bulk.restore',
  icon: 'restore',
  available: ({ context }) => context === 'trash',
  run: async ({ ids, api }) => {
    const r = await restore(api, ids);
    toast(t('media.restore.done', { count: ids.length }));
    return r;
  },
});

registerBulkAction({
  id: 'media.purge',
  group: 'danger',
  order: 20,
  label: 'media.bulk.purge',
  icon: 'trash',
  danger: true,
  role: 'admin',
  available: ({ context }) => context === 'trash' && hasRole('admin'),
  run: async ({ ids, api }) => {
    const ok = await confirmDialog({
      title: t('media.purge.title', { count: ids.length }),
      message: t('media.purge.message'),
      confirm: t('media.purge.confirm'),
      danger: true,
    });
    if (!ok) return {};
    const r = await purge(api, ids);
    toast(t('media.purge.done', { count: ids.length }));
    return r;
  },
});
