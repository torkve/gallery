// Upload: choose files or a folder (or drop them anywhere), batch options (target
// event, tags), per-file and overall progress, pause / resume / cancel / retry,
// results (imported, already in the library, ignored, failed) and a link to the
// last import. The work is done by the page-wide engine (engine.js), so uploads go
// on while browsing; this view only renders it.

import { h, uid } from '../../core/dom.js';
import { formatBytes, formatDuration } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { errorMessage } from '../../core/errors.js';
import { session } from '../../core/session.js';
import { createVirtualList } from '../../core/virtual-list.js';
import { mediaIcon } from '../../media/icons.js';
import { createViewerHost } from '../../media/viewer.js';
import { eventLabel, pickEvent, tagInput } from '../organize/pickers.js';
import { loadTags } from '../tags/model.js';
import { queueFiles } from './dropzone.js';
import { SUCCESS, TERMINAL, uploads } from './engine.js';
import { optionsStore, setBatchOptions } from './options.js';
import './strings.js';

const ROW_H = 64;

function statusText(it) {
  const pct = (n) => Math.floor((100 * n) / Math.max(1, it.size));
  switch (it.status) {
    case 'queued': return t('upload.status.queued');
    case 'hashing': return t('upload.status.hashing', { percent: pct(it.hashed) });
    case 'hashed':
    case 'checking': return t('upload.status.checking');
    case 'ready': return it.offset ? t('upload.status.readyResume', { percent: pct(it.offset) }) : t('upload.status.ready');
    case 'creating': return t('upload.status.creating');
    case 'uploading': return t('upload.status.uploading', { percent: pct(it.offset), done: formatBytes(it.offset), total: formatBytes(it.size) });
    case 'waiting': return t('upload.status.waiting', { seconds: Math.max(1, Math.round(((it.retryAt ?? Date.now()) - Date.now()) / 1000)), reason: errorMessage(it.error) });
    case 'finishing': return t('upload.status.finishing');
    case 'paused': return t('upload.status.paused');
    case 'needs-file': return t('upload.status.needsFile');
    case 'imported': return t('upload.status.imported');
    case 'duplicate': return t('upload.status.duplicate');
    case 'known': return t('upload.status.known');
    case 'ignored': return t('upload.status.ignored');
    case 'cancelled': return t('upload.status.cancelled');
    case 'skipped': return t(`upload.status.skipped.${it.error ?? 'unsupported'}`);
    case 'failed':
      if (it.error === 'read') return t('upload.status.failedRead');
      return t('upload.status.failed', { reason: errorMessage(it.error) });
    default: return it.status;
  }
}

function tone(it) {
  if (it.status === 'imported') return 'success';
  if (it.status === 'duplicate' || it.status === 'known') return 'info';
  if (it.status === 'ignored' || it.status === 'skipped' || it.status === 'cancelled') return 'muted';
  if (it.status === 'failed' || it.status === 'needs-file') return 'danger';
  if (it.status === 'waiting') return 'warning';
  return 'active';
}

export default async function UploadView(ctx) {
  const s = ctx.scope;
  const user = session.get().user;
  if (user) uploads.restore(user.id).catch(() => {});

  // --- choosing files ---
  const fileInput = h('input', { type: 'file', multiple: true, accept: 'image/*,video/*,.dng,.nef,.cr2,.cr3,.arw,.rw2,.orf,.raf,.pef,.srw,.heic,.heif', hidden: true, dataset: { testid: 'upload-files' } });
  const dirInput = h('input', { type: 'file', multiple: true, webkitdirectory: true, hidden: true, dataset: { testid: 'upload-folder' } });
  const fromInput = (input) => () => {
    const files = Array.from(input.files ?? []);
    queueFiles(files.map((file) => ({ file, path: file.webkitRelativePath || file.name })));
    input.value = '';
  };
  s.listen(fileInput, 'change', fromInput(fileInput));
  s.listen(dirInput, 'change', fromInput(dirInput));
  const chooseFiles = h('button', { type: 'button', class: 'primary', dataset: { action: 'choose-files' }, on: { click: () => fileInput.click() } }, icon('upload'), h('span', null, t('upload.chooseFiles')));
  const chooseDir = h('button', { type: 'button', dataset: { action: 'choose-folder' }, on: { click: () => dirInput.click() } }, icon('import'), h('span', null, t('upload.chooseFolder')));
  const zone = h('div', { class: 'card upload-zone', dataset: { testid: 'upload-zone' } },
    icon('upload', { class: 'upload-zone-icon' }),
    h('p', { class: 'upload-zone-title' }, t('upload.zone.title')),
    h('p', { class: 'muted small' }, t('upload.zone.hint')),
    h('div', { class: 'row' }, chooseFiles, chooseDir),
    fileInput, dirInput);

  // --- batch options ---
  const evNone = h('input', { type: 'radio', name: 'upload-event', value: 'none' });
  const evExisting = h('input', { type: 'radio', name: 'upload-event', value: 'existing', id: uid('ev-existing') });
  const evNew = h('input', { type: 'radio', name: 'upload-event', value: 'new', id: uid('ev-new') });
  const evPick = h('button', { type: 'button', class: 'small', dataset: { action: 'upload-pick-event' } });
  const evName = h('input', { type: 'text', maxlength: 200, placeholder: t('upload.options.newEventPlaceholder'), 'aria-label': t('upload.options.newEventName'), dataset: { testid: 'upload-new-event' } });
  const tagChips = h('ul', { class: 'tag-chips list-plain', 'aria-label': t('upload.options.tags') });
  const ti = s.own(tagInput({
    api: ctx.api,
    allowCreate: true,
    label: t('upload.options.addTag'),
    exclude: () => new Set(optionsStore.get().tags),
    onPick: (tag) => {
      const o = optionsStore.get();
      setBatchOptions({ tags: [...new Set([...o.tags, tag.id])], tagNames: { ...o.tagNames, [tag.id]: tag.path } });
    },
  }));

  function renderOptions() {
    const o = optionsStore.get();
    evNone.checked = o.event.mode === 'none';
    evExisting.checked = o.event.mode === 'existing';
    evNew.checked = o.event.mode === 'new';
    evPick.textContent = o.event.mode === 'existing' && o.event.id ? (o.event.label ?? `#${o.event.id}`) : t('upload.options.pickEvent');
    if (document.activeElement !== evName) evName.value = o.event.mode === 'new' ? (o.event.name ?? '') : evName.value;
    tagChips.replaceChildren(...o.tags.map((id) => h('li', { class: 'tag-chip' },
      h('span', null, o.tagNames?.[id] ?? `#${id}`),
      h('button', {
        type: 'button', class: 'tag-chip-remove', 'aria-label': t('tags.chip.remove', { name: o.tagNames?.[id] ?? id }),
        on: { click: () => setBatchOptions({ tags: optionsStore.get().tags.filter((x) => x !== id) }) },
      }, icon('close')))));
  }
  const setEvent = (patch) => setBatchOptions({ event: { ...optionsStore.get().event, ...patch } });
  s.listen(evNone, 'change', () => setEvent({ mode: 'none' }));
  s.listen(evExisting, 'change', async () => {
    if (!optionsStore.get().event.id) evPick.click();
    else setEvent({ mode: 'existing' });
  });
  s.listen(evNew, 'change', () => setEvent({ mode: 'new', name: evName.value.trim() }));
  s.listen(evName, 'input', () => setEvent({ mode: 'new', name: evName.value.trim() }));
  s.listen(evName, 'focus', () => {
    if (optionsStore.get().event.mode !== 'new') setEvent({ mode: 'new', name: evName.value.trim() });
  });
  s.listen(evPick, 'click', async () => {
    const c = await pickEvent({ api: ctx.api, title: t('upload.options.pickEvent') });
    if (c && !c.create) setEvent({ mode: 'existing', id: c.id, label: eventLabel(c.event ?? c) });
    else renderOptions();
  });
  s.add(optionsStore.subscribe(renderOptions));
  // Names of tags chosen in an earlier visit.
  loadTags(ctx.api).then((tree) => {
    const o = optionsStore.get();
    const names = { ...o.tagNames };
    const tags = o.tags.filter((id) => tree.byId.has(id));
    for (const id of tags) names[id] = tree.byId.get(id).path;
    setBatchOptions({ tags, tagNames: names });
  }).catch(() => {});

  const options = h('details', { class: 'card upload-options', open: true },
    h('summary', null, h('strong', null, t('upload.options.title'))),
    h('fieldset', { class: 'stack upload-event' },
      h('legend', null, t('upload.options.event')),
      h('label', { class: 'field-inline' }, evNone, h('span', null, t('upload.options.eventNone'))),
      h('div', { class: 'field-inline' }, evExisting, h('label', { for: evExisting.id }, t('upload.options.eventExisting')), evPick),
      h('div', { class: 'field-inline' }, evNew, h('label', { for: evNew.id }, t('upload.options.eventNew')), evName)),
    h('div', { class: 'field' }, h('span', { class: 'field-label' }, t('upload.options.tags')), tagChips, ti.el),
    h('p', { class: 'muted small' }, t('upload.options.hint')));

  // --- controls and summary ---
  const overall = h('progress', { class: 'upload-overall', max: 100, value: 0, 'aria-label': t('upload.overall') });
  const summaryText = h('p', { class: 'upload-summary', role: 'status', 'aria-live': 'polite' });
  const pauseAll = h('button', { type: 'button', dataset: { action: 'pause-all' }, on: { click: () => (uploads.paused ? uploads.resumeAll() : uploads.pauseAll()) } });
  const retryAll = h('button', { type: 'button', hidden: true, dataset: { action: 'retry-failed' }, on: { click: () => uploads.retryFailed() } }, icon('refresh'), h('span', null, t('upload.retryFailed')));
  const clearDone = h('button', { type: 'button', hidden: true, dataset: { action: 'clear-finished' }, on: { click: () => uploads.clearFinished() } }, t('upload.clearFinished'));
  const lastImport = h('a', { class: 'button', href: '/last-import', hidden: true, dataset: { testid: 'upload-last-import' } }, icon('import'), h('span', null, t('upload.lastImport')));
  const batchNotes = h('ul', { class: 'list-plain upload-batch-notes' });
  const needsFile = h('div', { class: 'notice notice-warning upload-needs-file', hidden: true });

  // --- the list ---
  let items = [];
  let viewIds = [];
  const viewer = createViewerHost(ctx, { ids: () => viewIds });
  // A row is built once and then updated in place: progress ticks only change
  // texts and the bar, and the action buttons are rebuilt only when the set of
  // actions changes (a button under the pointer must not be replaced mid-click).
  const actionSet = (it) => {
    const out = [];
    if (it.status === 'paused') out.push('resume');
    else if (!TERMINAL.has(it.status) && it.status !== 'needs-file') out.push('pause');
    if (it.status === 'failed' && it.file) out.push('retry');
    if (it.status === 'needs-file') out.push('discard');
    else if (!TERMINAL.has(it.status)) out.push('cancel');
    return out;
  };
  const ACTIONS = {
    resume: [() => t('upload.resume'), () => mediaIcon('play'), (it) => uploads.resume(it.key)],
    pause: [() => t('upload.pause'), () => mediaIcon('pause'), (it) => uploads.pause(it.key)],
    retry: [() => t('upload.retry'), () => icon('refresh'), (it) => uploads.retry(it.key)],
    discard: [() => t('upload.discard'), () => icon('close'), (it) => uploads.discard(it.key)],
    cancel: [() => t('upload.cancel'), () => icon('close'), (it) => uploads.cancel(it.key)],
  };
  function updateRow(node, it) {
    const r = node._parts;
    const pct = it.status === 'hashing' ? it.hashed / Math.max(1, it.size) : TERMINAL.has(it.status) ? 1 : it.offset / Math.max(1, it.size);
    const toneClass = `tone-${tone(it)}`;
    if (r.tone !== toneClass) {
      if (r.tone) node.classList.remove(r.tone);
      node.classList.add(toneClass);
      r.tone = toneClass;
    }
    node.dataset.status = it.status;
    const text = statusText(it);
    if (r.status.textContent !== text) r.status.textContent = text;
    r.fill.style.setProperty('--p', String(Math.round(pct * 100)));
    const acts = actionSet(it).join(',');
    if (acts !== r.acts) {
      r.acts = acts;
      r.actions.replaceChildren(...actionSet(it).map((a) => {
        const [label, ic, run] = ACTIONS[a];
        return h('button', { type: 'button', class: 'icon-button', 'aria-label': label(), title: label(), dataset: { action: a }, on: { click: () => run(it) } }, ic());
      }));
    }
    const linked = !!(it.mediaId && SUCCESS.has(it.status));
    if (linked !== r.linked) {
      r.linked = linked;
      const name = linked
        ? h('a', { href: `/upload?view=${it.mediaId}`, class: 'upload-name', on: { click: (e) => { e.preventDefault(); viewer.open(it.mediaId); } } }, it.relPath || it.name)
        : h('span', { class: 'upload-name' }, it.relPath || it.name);
      r.name.replaceWith(name);
      r.name = name;
    }
  }
  function row(i) {
    const it = items[i];
    if (!it) return h('div');
    const parts = {
      name: h('span', { class: 'upload-name' }, it.relPath || it.name),
      status: h('span', { class: 'upload-status small' }),
      fill: h('span', { class: 'upload-bar-fill' }),
      actions: h('div', { class: 'upload-row-actions' }),
      acts: null,
      linked: false,
      tone: null,
    };
    const node = h('div', { class: 'upload-row', role: 'listitem', dataset: { key: it.key } },
      h('div', { class: 'upload-row-main' }, parts.name, h('span', { class: 'muted small upload-size' }, formatBytes(it.size)), parts.status),
      h('span', { class: 'upload-bar', 'aria-hidden': 'true' }, parts.fill),
      parts.actions);
    node._parts = parts;
    updateRow(node, it);
    return node;
  }
  const shown = new Map(); // index → rendered row node
  const list = s.own(createVirtualList({
    count: 0,
    scroller: 'window',
    estimateSize: () => ROW_H,
    measure: false,
    render: (i) => {
      const node = row(i);
      shown.set(i, node);
      return node;
    },
    release: (i) => shown.delete(i),
    getKey: (i) => items[i]?.key ?? `x${i}`,
    stickyTop: () => document.querySelector('.topbar')?.getBoundingClientRect().height ?? 0,
    role: 'list',
    class: 'upload-list',
  }));
  list.el.setAttribute('aria-label', t('upload.listLabel'));

  let startedAt = null;
  let startedBytes = 0;
  let lastKeys = '';
  function render() {
    items = uploads.list();
    viewIds = items.filter((it) => it.mediaId && SUCCESS.has(it.status)).map((it) => it.mediaId);
    const keys = items.map((it) => it.key).join(',');
    if (keys.startsWith(lastKeys) || !lastKeys) {
      list.setCount(items.length); // appended (or first render)
    } else {
      list.invalidate(0, { count: items.length }); // removed (cleared finished)
    }
    lastKeys = keys;
    for (const [i, node] of Array.from(shown)) {
      const it = items[i];
      if (it && node.dataset.key === it.key) updateRow(node, it);
      else list.refresh(i);
    }
    const sm = uploads.summary();
    overall.value = Math.round(sm.progress * 100);
    overall.hidden = !sm.files;
    // Remaining time from the transfer rate since the batch became active.
    let eta = '';
    if (sm.active) {
      const sent = items.reduce((n, it) => n + (it.offset || 0), 0);
      if (startedAt === null) {
        startedAt = performance.now();
        startedBytes = sent;
      }
      const elapsed = (performance.now() - startedAt) / 1000;
      const rate = elapsed > 3 ? (sent - startedBytes) / elapsed : 0;
      const left = items.filter((it) => !TERMINAL.has(it.status)).reduce((n, it) => n + it.size - (it.offset || 0), 0);
      if (rate > 0) eta = t('upload.eta', { time: formatDuration(left / rate), rate: `${formatBytes(rate)}/s` });
    } else {
      startedAt = null;
    }
    const counts = {};
    for (const it of items) counts[it.status] = (counts[it.status] ?? 0) + 1;
    const parts = [];
    if (sm.files) parts.push(t('upload.summary.files', { done: sm.settled, total: sm.files }));
    if (counts.imported) parts.push(t('upload.summary.imported', { count: counts.imported }));
    const already = (counts.duplicate ?? 0) + (counts.known ?? 0);
    if (already) parts.push(t('upload.summary.already', { count: already }));
    if (counts.ignored) parts.push(t('upload.summary.ignored', { count: counts.ignored }));
    if (counts.failed) parts.push(t('upload.summary.failed', { count: counts.failed }));
    if (counts.skipped) parts.push(t('upload.summary.skipped', { count: counts.skipped }));
    if (eta) parts.push(eta);
    if (sm.loginNeeded) parts.push(t('error.unauthenticated'));
    summaryText.textContent = parts.length ? parts.join(' · ') : t('upload.summary.empty');
    pauseAll.replaceChildren(mediaIcon(uploads.paused ? 'play' : 'pause'), h('span', null, uploads.paused ? t('upload.resumeAll') : t('upload.pauseAll')));
    pauseAll.hidden = !sm.files || (!sm.active && !uploads.paused && !items.some((it) => it.status === 'paused'));
    retryAll.hidden = !counts.failed;
    clearDone.hidden = !items.some((it) => TERMINAL.has(it.status));
    lastImport.hidden = !uploads.summary().lastImportAt;
    needsFile.hidden = !sm.waiting;
    needsFile.textContent = t('upload.needsFile', { count: sm.waiting });
    batchNotes.replaceChildren(...uploads.batches().filter((b) => b.result).map((b) => {
      const r = b.result;
      const bits = [];
      if (r.error) {
        return h('li', { class: 'notice notice-error small row' },
          h('span', null, t('upload.batch.failed', { reason: errorMessage(r.error) })),
          b.blocked ? h('button', { type: 'button', class: 'small', dataset: { action: 'retry-batch' }, on: { click: () => uploads.retryBatch(b.id) } }, t('upload.retry')) : null,
          b.blocked ? h('button', { type: 'button', class: 'small', dataset: { action: 'dismiss-batch' }, on: { click: () => uploads.dismissBatch(b.id) } }, t('common.dismiss')) : null);
      }
      if (r.event) bits.push(h('span', null, t('upload.batch.event'), ' ', h('a', { href: `/events/${r.event.id}` }, eventLabel(r.event))));
      if (r.tagged) bits.push(h('span', null, t('upload.batch.tagged', { count: r.tagged })));
      return bits.length ? h('li', { class: 'notice notice-success small' }, bits.flatMap((x, i) => (i ? [' · ', x] : [x]))) : null;
    }).filter(Boolean));
  }
  s.add(uploads.subscribe(render));
  s.interval(() => {
    if (items.some((it) => it.status === 'waiting')) render();
  }, 1000);
  render();

  const el = h('section', { class: 'view view-upload' },
    h('div', { class: 'view-header' }, h('h1', null, t('nav.upload')), h('div', { class: 'row' }, pauseAll, retryAll, clearDone, lastImport)),
    zone,
    options,
    h('div', { class: 'card stack upload-progress' }, summaryText, overall, needsFile, batchNotes, list.el),
    h('p', { class: 'muted small' }, t('upload.persistNote')));
  return { el, update: (c) => viewer.update(c) };
}
