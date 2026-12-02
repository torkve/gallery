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
import { toast, toastError } from '../core/ui/toast.js';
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

/** Shotwell's one-step rating change, clamped to rejected (−1) … 5 stars. */
export function adjustedRating(rating, delta) {
  const r = Number.isInteger(rating) ? rating : 0;
  return Math.max(-1, Math.min(5, r + delta));
}

/** Above this many unknown ratings, read them from the listing pages instead of per item. */
const PER_ITEM_READS = 200;

/**
 * Ratings of `ids` from the server: pages of `GET /media` (`listQuery`: the grid's
 * filters, 500 per page) when many are wanted, then `GET /media/{id}` for the rest.
 */
async function readRatings(api, ids, listQuery) {
  const out = new Map();
  const want = new Set(ids);
  if (listQuery && want.size > PER_ITEM_READS) {
    let cursor;
    do {
      const res = await api.get('/media', { query: { ...listQuery, limit: 500, cursor } });
      for (const it of res?.items ?? []) {
        if (want.delete(it.id) && Number.isInteger(it.rating)) out.set(it.id, it.rating);
      }
      cursor = res?.next;
    } while (cursor && want.size);
  }
  const queue = [...want];
  const worker = async () => {
    while (queue.length) {
      const id = queue.shift();
      try {
        const d = await api.get(`/media/${id}`);
        if (Number.isInteger(d?.rating)) out.set(id, d.rating);
      } catch (e) {
        if (e?.code !== 'not_found') throw e;
      }
    }
  };
  await Promise.all([worker(), worker(), worker(), worker()]);
  return out;
}

/**
 * Shotwell's "increase / decrease rating" (`>` / `<`): every item moves one step
 * from its own rating, sent as absolute `set_rating` ops (one per resulting rating).
 * `ratingOf(id)` gives the known rating (undefined → read from the server, see
 * readRatings; `listQuery` is the listing's filters); `apply` is the grid's result
 * handler, called once per op.
 */
export async function adjustRating(api, ids, delta, ratingOf, apply = (p) => p, listQuery = null) {
  const ratings = new Map();
  const unknown = [];
  for (const id of ids) {
    const r = ratingOf?.(id);
    if (Number.isInteger(r)) ratings.set(id, r);
    else unknown.push(id);
  }
  if (unknown.length) for (const [id, r] of await readRatings(api, unknown, listQuery)) ratings.set(id, r);
  const groups = new Map();
  for (const [id, r] of ratings) {
    const next = adjustedRating(r, delta);
    if (next === r) continue;
    if (!groups.has(next)) groups.set(next, []);
    groups.get(next).push(id);
  }
  for (const [rating, group] of groups) await apply(setRating(api, group, rating));
  return {};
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

/**
 * Shotwell's "Remove from library" question. Resolves to `false` (remove, keep the
 * files on disk), `true` (also move the files to the server trash) or `null` (cancel).
 */
export async function removeDialog(count) {
  const d = openDialog({
    title: t('media.remove.title', { count }),
    content: h('div', { class: 'stack', dataset: { testid: 'remove-dialog' } },
      h('p', null, t('media.remove.message', { count })),
      h('p', { class: 'muted small' }, t('media.remove.trashHint', { count }))),
    actions: [
      { label: t('common.cancel'), value: null },
      { label: t('media.remove.trashFiles'), value: 'trash', danger: true },
      { label: t('media.remove.keepFiles'), value: 'keep', primary: true },
    ],
  });
  const v = await d.result;
  return v === 'keep' ? false : v === 'trash' ? true : null;
}

/** POST /media/remove: the items leave the library (files kept unless `deleteFiles`). */
export async function removeFromLibrary(api, ids, deleteFiles) {
  const res = await api.post('/media/remove', { media: ids, delete_files: !!deleteFiles });
  changedEvent(ids);
  const skipped = new Set(res?.skipped ?? []);
  return { removed: ids.filter((id) => !skipped.has(id)) };
}

/** Asks (removeDialog) and removes; resolves to a grid result. */
export async function confirmRemove(api, ids) {
  const deleteFiles = await removeDialog(ids.length);
  if (deleteFiles === null) return {};
  const r = await removeFromLibrary(api, ids, deleteFiles);
  toast(t(deleteFiles ? 'media.remove.doneTrashed' : 'media.remove.done', { count: r.removed.length }));
  return r;
}

/**
 * POST /media/{id}/duplicate for each item (Shotwell "Duplicate"); the copies sit
 * next to their originals, so the grid reloads. Resolves to a grid result.
 */
export async function duplicate(api, ids) {
  const created = [];
  let failure = null;
  for (const id of ids) {
    try {
      const d = await api.post(`/media/${id}/duplicate`);
      if (Number.isInteger(d?.id)) created.push(d.id);
    } catch (e) {
      failure = e;
      break;
    }
  }
  if (created.length) changedEvent(created);
  if (failure) {
    if (!created.length) throw failure;
    toastError(failure);
  }
  toast(t('media.duplicate.done', { count: created.length }));
  return { created, reload: true };
}

/** One text value for many items (Shotwell's multi-item "Edit title / comment"). */
export function textDialog({ title, label, value = '', multiline = false }) {
  let input;
  const d = openDialog({
    title,
    content: (close) => {
      const f = field({ label, name: 'value', type: multiline ? 'textarea' : 'text', value, attrs: { maxlength: multiline ? '10000' : '1000' } });
      input = f.input;
      return h('form', { class: 'form', on: { submit: (e) => { e.preventDefault(); close(input.value); } } }, f.el);
    },
    actions: [
      { label: t('common.cancel'), value: null },
      { label: t('common.save'), primary: true, run: () => { d.close(input.value); return false; } },
    ],
  });
  return d.result;
}

/** The value every item shares (from loaded summaries), else ''. */
function sharedValue(ids, valueOf) {
  let v;
  for (const id of ids) {
    const x = valueOf(id);
    if (x === undefined) return '';
    if (v === undefined) v = x ?? '';
    else if ((x ?? '') !== v) return '';
  }
  return v ?? '';
}

/** Asks for a title and sets it on all items (empty clears). */
export async function editTitles(api, ids, source) {
  const v = await textDialog({
    title: t('media.titles.title', { count: ids.length }),
    label: t('media.info.title'),
    value: sharedValue(ids, (id) => source?.item(id)?.title),
  });
  if (v === null) return {};
  const title = v.trim() || null;
  await bulkOp(api, ids, 'set_title', { title });
  return { changed: ids, patch: { title } };
}

/** Asks for a comment and sets it on all items (empty clears). */
export async function editComments(api, ids, comment0) {
  const v = await textDialog({
    title: t('media.comments.title', { count: ids.length }),
    label: t('media.info.comment'),
    value: comment0 ?? '',
    multiline: true,
  });
  if (v === null) return {};
  const comment = v.trim() || null;
  await bulkOp(api, ids, 'set_comment', { comment });
  // Not part of MediaSummary: nothing to re-read.
  return { changed: ids, patch: {} };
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

/**
 * Menu items for setting a rating; `run(rating)` is called. With `adjust`, the menu
 * also offers Shotwell's "Increase / Decrease rating" (`adjust(+1)` / `adjust(-1)`).
 */
export function ratingMenuItems(run, { adjust } = {}) {
  const items = [];
  if (adjust) {
    items.push({ label: t('media.rating.increase'), run: () => adjust(1) });
    items.push({ label: t('media.rating.decrease'), run: () => adjust(-1) });
    items.push({ separator: true });
  }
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
  menu: ({ ids, api, done, source, apply }) => ratingMenuItems((r) => done(setRating(api, ids, r)), {
    adjust: (delta) => done(adjustRating(api, ids, delta, (id) => source?.item(id)?.rating, apply, source?.filters)),
  }),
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
  role: 'admin', // hiding and unhiding: administrators only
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
  role: 'admin',
  // The Hidden view, and any library listing whose filters let hidden items in.
  available: ({ context, source }) => context === 'hidden'
    || (context === 'library' && ['true', 'only'].includes(String(source?.filters?.hidden ?? ''))),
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
  id: 'media.title',
  group: 'organize',
  order: 40,
  label: 'media.bulk.title',
  icon: 'edit',
  available: inLibrary,
  run: ({ ids, api, source }) => editTitles(api, ids, source),
});

registerBulkAction({
  id: 'media.comment',
  group: 'organize',
  order: 41,
  label: 'media.bulk.comment',
  icon: 'edit',
  available: inLibrary,
  run: async ({ ids, api }) => {
    const comment0 = ids.length === 1 ? (await api.get(`/media/${ids[0]}`))?.comment : null;
    return editComments(api, ids, comment0);
  },
});

registerBulkAction({
  id: 'media.duplicate',
  group: 'file',
  order: 50,
  label: 'media.bulk.duplicate',
  icon: 'copy',
  available: inLibrary,
  run: ({ ids, api }) => duplicate(api, ids),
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
  id: 'media.remove',
  group: 'danger',
  order: 15,
  label: 'media.bulk.remove',
  icon: 'removeLib',
  danger: true,
  role: 'editor', // POST /media/remove: role ≥ editor
  available: inLibrary,
  run: ({ ids, api }) => confirmRemove(api, ids),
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
