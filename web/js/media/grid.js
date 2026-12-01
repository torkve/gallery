// The media grid: a virtualised justified grid over a MediaSource, with day headers,
// an optional month scrubber, selection, keyboard navigation, the bulk bar and the
// viewer (in the URL as ?view=<id>). Contract: js/media/README.txt.

import { h, focus, announce } from '../core/dom.js';
import { formatDate } from '../core/format.js';
import { getLang, t } from '../core/i18n.js';
import { shortcut } from '../core/keys.js';
import { hasRole } from '../core/session.js';
import { bus } from '../core/store.js';
import { toast, toastError } from '../core/ui/toast.js';
import { createVirtualList } from '../core/virtual-list.js';
import { errorMessage } from '../core/errors.js';
import { createBulkBar, runBulkAction } from './bulk-bar.js';
import { changesReady, followChanges } from './changes.js';
import { listBulkActions, mediaDragHandler } from './extensions.js';
import { mediaIcon } from './icons.js';
import { aspectOf, estimateHeight, justifiedRows } from './layout.js';
import { createSelection, MAX_SELECTION } from './selection.js';
import { createMediaSource, dayOf } from './source.js';
import { createThumbLoader } from './thumbs.js';
import { createViewer, goBack, viewerUrl } from './viewer.js';
import * as actions from './actions.js';
import './strings.js';

const GAP = 4;
const HEADER_H = 44;
const MAX_LOADED = 6000; // items kept in memory before far segments are evicted
const PREFETCH_SCREENS = 1.5;
const MAX_PARALLEL = 3;
const LONG_PRESS_MS = 450;

function isPhone() {
  return window.matchMedia('(max-width: 760px)').matches;
}

function topbarHeight() {
  const v = getComputedStyle(document.documentElement).getPropertyValue('--topbar-height');
  return parseFloat(v) || 56;
}

const dayLabelCache = new Map();
function dayLabel(day) {
  if (!day) return t('media.undated');
  const key = `${getLang()}|${day}`;
  let s = dayLabelCache.get(key);
  if (!s) {
    const [y, m, d] = day.split('-').map(Number);
    s = formatDate(new Date(y, m - 1, d), { dateStyle: undefined, weekday: 'short', day: 'numeric', month: 'long', year: 'numeric' });
    dayLabelCache.set(key, s);
  }
  return s;
}

function monthLabel(month, style = 'long') {
  if (!month) return t('media.undated');
  const [y, m] = month.split('-').map(Number);
  return formatDate(new Date(y, m - 1, 1), { dateStyle: undefined, month: style, year: 'numeric' });
}

/**
 * @param {object} ctx  the view context (api, scope, navigate, query, path)
 * @param {object} [opts] see README.txt
 */
export function createMediaGrid(ctx, opts = {}) {
  const scope = ctx.scope.child();
  const api = ctx.api;
  let destroyed = false;
  // The router may dispose ctx.scope before the view's destroy() runs.
  scope.add(() => {
    destroyed = true;
  });
  const query = { ...(opts.query ?? {}) };
  const source = createMediaSource(api, query, { itemFilter: opts.itemFilter });
  scope.add(() => source.destroy());
  const selection = createSelection();
  const group = source.segmented && opts.group !== 'none' ? 'day' : 'none';
  const context = opts.bulkContext ?? 'library';
  const canEdit = () => hasRole('editor');
  let width = 0;
  let focusId = null; // keyboard focus (roving tabindex)
  let selectMode = false; // touch: after a long press, taps toggle
  const recentLocal = new Map(); // id → time of a local change (skip echo from /changes)

  // ---- DOM skeleton -----------------------------------------------------------

  const sticky = h('div', { class: 'media-sticky', 'aria-hidden': 'true' }, h('span', { class: 'media-sticky-label' }));
  const empty = h('div', { class: 'media-empty notice', hidden: true }, opts.empty ?? t('media.empty'));
  const status = h('p', { class: 'media-status muted small', role: 'status' });
  const body = h('div', { class: 'media-body' });
  const el = h('div', {
    class: ['media-grid', `media-group-${group}`, opts.scrubber && source.segmented && 'has-scrubber'],
    dataset: { testid: 'media-grid', context },
  }, sticky, body, empty, status);

  const loader = createThumbLoader({ rootMargin: '250px 0px' });
  scope.add(() => loader.destroy());

  // ---- per-segment layout -----------------------------------------------------

  const target = () => opts.rowHeight ?? (isPhone() ? 120 : 220);

  /** Entries of a segment: [{ kind: 'ph'|'hdr'|'row', height, ... }]. */
  function layoutSegment(s) {
    if (s.state !== 'loaded') {
      return [{ kind: 'ph', height: s.knownHeight?.width === width ? s.knownHeight.height : estimateSegment(s) }];
    }
    if (s.layout && s.layout.width === width && s.layout.version === s.version) return s.layout.entries;
    const entries = [];
    const items = s.items;
    const runs = [];
    if (group === 'day') {
      let start = 0;
      for (let i = 1; i <= items.length; i++) {
        if (i === items.length || dayOf(items[i]) !== dayOf(items[start])) {
          runs.push({ start, end: i, day: s.undated ? null : dayOf(items[start]) });
          start = i;
        }
      }
    } else if (items.length) {
      runs.push({ start: 0, end: items.length, day: undefined });
    }
    for (const run of runs) {
      if (group === 'day') entries.push({ kind: 'hdr', height: HEADER_H, start: run.start, end: run.end, day: run.day });
      const rows = justifiedRows((i) => aspectOf(items[run.start + i]), { width, target: target(), gap: GAP, count: run.end - run.start });
      for (const r of rows) {
        entries.push({ kind: 'row', height: r.height + GAP, start: run.start + r.start, end: run.start + r.end, rowH: r.height, x: r.x, w: r.w });
      }
    }
    s.layout = { width, version: s.version, entries };
    return entries;
  }

  function estimateSegment(s) {
    const tgt = target();
    let hgt = 0;
    const days = group === 'day' ? s.days ?? [{ count: s.count }] : [{ count: s.count }];
    for (const d of days) {
      hgt += (group === 'day' ? HEADER_H : 0) + estimateHeight(d.count, { width: Math.max(width, 200), target: tgt, gap: GAP });
    }
    return Math.max(hgt, 60);
  }

  // Flat index over segments: bases[k] = first vlist index of segment k.
  let bases = new Int32Array(1);
  let entriesOf = [];
  const segByKey = new Map();

  function rebuild() {
    const segs = source.segments;
    entriesOf = segs.map((s) => {
      s.version = s.version ?? 0;
      return layoutSegment(s);
    });
    bases = new Int32Array(segs.length + 1);
    segByKey.clear();
    for (let k = 0; k < segs.length; k++) {
      bases[k + 1] = bases[k] + entriesOf[k].length;
      segByKey.set(segs[k].key, k);
    }
    return bases[segs.length];
  }

  function segAt(i) {
    let lo = 0;
    let hi = entriesOf.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (bases[mid] <= i) lo = mid;
      else hi = mid - 1;
    }
    return lo;
  }

  function entryAt(i) {
    const k = segAt(i);
    return { k, s: source.segments[k], e: entriesOf[k][i - bases[k]], local: i - bases[k] };
  }

  function keyAt(i) {
    const { s, e } = entryAt(i);
    if (!e) return `${s?.key}|x${i}`;
    if (e.kind === 'ph') return `${s.key}|ph`;
    return `${s.key}|${e.kind === 'hdr' ? 'h' : 'r'}${e.start}`;
  }

  /** vlist index of the entry holding item `local` of segment k (row), or -1. */
  function rowIndexOf(k, local) {
    const entries = entriesOf[k];
    let lo = 0;
    let hi = entries.length - 1;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      const e = entries[mid];
      if (e.kind === 'ph') return bases[k] + mid;
      if (local < e.start) hi = mid - 1;
      else if (local >= e.end) lo = mid + 1;
      else if (e.kind === 'hdr') lo = mid + 1; // the run's rows follow its header
      else return bases[k] + mid;
    }
    return -1;
  }

  /** A placeholder that became content keeps the same relative position. */
  function resolveAnchor(key, delta, oldSize) {
    const bar = key.lastIndexOf('|');
    if (key.slice(bar + 1) !== 'ph') return null;
    const k = segByKey.get(key.slice(0, bar));
    if (k === undefined || source.segments[k].state !== 'loaded' || !(oldSize > 0) || !(delta > 0)) return null;
    const start = vlist.offsetOf(bases[k]);
    const height = vlist.offsetOf(bases[k + 1]) - start;
    return start + Math.min(1, Math.max(0, delta / oldSize)) * height;
  }

  function indexOfKey(key) {
    const bar = key.lastIndexOf('|');
    const k = segByKey.get(key.slice(0, bar));
    if (k === undefined) return -1;
    const rest = key.slice(bar + 1);
    if (rest === 'ph') return bases[k];
    const n = Number(rest.slice(1));
    if (!Number.isFinite(n)) return bases[k];
    const s = source.segments[k];
    if (s.state !== 'loaded') return bases[k];
    const idx = rowIndexOf(k, Math.min(n, Math.max(0, s.items.length - 1)));
    if (idx < 0) return bases[k];
    if (rest[0] === 'h' && idx > bases[k] && entriesOf[k][idx - bases[k] - 1]?.kind === 'hdr') return idx - 1;
    return idx;
  }

  // ---- rendering ---------------------------------------------------------------

  const tiles = new Map(); // id → tile element (rendered only)
  const headers = new Set(); // rendered day header elements

  function renderEntry(i) {
    const { k, s, e } = entryAt(i);
    if (!e) return h('div');
    if (e.kind === 'ph') return renderPlaceholder(s, e, k);
    if (e.kind === 'hdr') return renderHeader(s, e, k);
    return renderRow(s, e, k);
  }

  function renderPlaceholder(s, e) {
    const node = h('div', { class: ['media-ph', s.state === 'error' && 'media-ph-error'], dataset: { seg: s.key }, style: { height: `${e.height}px` } });
    if (s.state === 'error') {
      node.append(h('div', { class: 'media-ph-msg' },
        h('span', null, errorMessage(s.error)),
        h('button', { type: 'button', on: { click: () => loadSegment(s) } }, t('common.retry'))));
    }
    return node;
  }

  function renderHeader(s, e) {
    const ids = s.items.slice(e.start, e.end).map((it) => it.id);
    const box = h('input', {
      type: 'checkbox',
      class: 'media-day-check',
      'aria-label': t('media.selectDay', { day: dayLabel(e.day) }),
      on: {
        change: () => {
          if (box.checked) selection.add(ids);
          else selection.remove(ids);
          if (box.checked && selection.full) toast(t('media.selectLimit', { count: MAX_SELECTION }));
        },
      },
    });
    const node = h('div', { class: 'media-day', role: 'presentation', dataset: { seg: s.key, day: e.day ?? '' } },
      box,
      h('h2', { class: 'media-day-label' }, dayLabel(e.day)),
      h('span', { class: 'media-day-count muted small' }, t('media.count', { count: e.end - e.start })));
    node._ids = ids;
    node._box = box;
    syncHeader(node);
    headers.add(node);
    return node;
  }

  function syncHeader(node) {
    const ids = node._ids;
    let n = 0;
    for (const id of ids) if (selection.has(id)) n += 1;
    node._box.checked = n > 0 && n === ids.length;
    node._box.indeterminate = n > 0 && n < ids.length;
  }

  function renderRow(s, e) {
    const node = h('div', { class: 'media-row', role: 'presentation', style: { '--h': `${e.rowH}px`, height: `${e.height}px` } });
    for (let j = e.start; j < e.end; j++) {
      const item = s.items[j];
      node.append(renderTile(item, e.x[j - e.start], e.w[j - e.start], e.rowH));
    }
    return node;
  }

  function badges(item) {
    const out = [];
    if (item.kind === 'video') {
      out.push(h('span', { class: 'media-badge media-badge-video' }, mediaIcon('play', { filled: true }), item.duration_ms ? h('span', null, clock(item.duration_ms)) : null));
    }
    if (item.live) out.push(h('span', { class: 'media-badge' }, mediaIcon('live')));
    if (item.format === 'raw') out.push(h('span', { class: 'media-badge media-badge-text' }, 'RAW'));
    if (item.offline) out.push(h('span', { class: 'media-badge media-badge-warn', title: t('media.offline') }, mediaIcon('offline')));
    const extra = opts.itemBadges?.(item);
    if (extra) out.push(...[].concat(extra));
    return out;
  }

  function overlay(item) {
    const out = [];
    if (item.flagged) out.push(h('span', { class: 'media-flag', title: t('media.flagged') }, mediaIcon('flag', { filled: true })));
    if (item.rating > 0) out.push(h('span', { class: 'media-stars', title: t('media.rating.n', { count: item.rating }) }, '★'.repeat(item.rating)));
    if (item.rating < 0) out.push(h('span', { class: 'media-stars media-rejected', title: t('media.rating.reject') }, '✕'));
    return out;
  }

  function tileLabel(item) {
    const parts = [item.title || (item.kind === 'video' ? t('media.kind.video') : t('media.kind.photo'))];
    if (item.taken_at?.local) parts.push(formatDate(item.taken_at.local, { dateStyle: 'medium', timeStyle: 'short' }));
    if (item.rating > 0) parts.push(t('media.rating.n', { count: item.rating }));
    if (item.flagged) parts.push(t('media.flagged'));
    return parts.join(', ');
  }

  function renderTile(item, x, w, rowH) {
    const img = h('img', { class: 'media-thumb', alt: '', draggable: 'false' });
    const check = h('span', { class: 'media-check', 'aria-hidden': 'true' }, mediaIcon('check'));
    const tile = h('div', {
      class: ['media-tile', item.kind === 'video' && 'is-video', item.hidden && 'is-hidden', selection.has(item.id) && 'selected', focusId === item.id && 'focused'],
      role: 'option',
      tabindex: focusId === item.id ? '0' : '-1',
      'aria-selected': String(selection.has(item.id)),
      'aria-label': tileLabel(item),
      dataset: { id: item.id },
      style: { '--x': `${x}px`, '--w': `${w}px` },
    }, h('span', { class: 'media-kind', 'aria-hidden': 'true' }, mediaIcon(item.kind === 'video' ? 'video' : 'image')), img,
    h('span', { class: 'media-badges' }, badges(item)),
    h('span', { class: 'media-overlay' }, overlay(item)),
    check);
    tile._item = item;
    tile._img = img;
    tiles.set(item.id, tile);
    loader.observe(img, item, Math.max(w, rowH));
    return tile;
  }

  function releaseEntry(i, node) {
    if (node.classList.contains('media-row')) {
      for (const tile of node.children) {
        if (tiles.get(Number(tile.dataset.id)) === tile) tiles.delete(Number(tile.dataset.id));
        if (tile._img) loader.unobserve(tile._img);
      }
    } else if (node.classList.contains('media-day')) {
      headers.delete(node);
    }
  }

  function updateTile(id) {
    const tile = tiles.get(id);
    if (!tile) return;
    const item = source.item(id);
    if (!item) return;
    const prev = tile._item;
    tile._item = item;
    if (prev && prev.edits_rev !== item.edits_rev && tile._img) {
      // New edit revision: a new thumbnail URL.
      loader.unobserve(tile._img);
      tile._img.classList.remove('loaded');
      loader.observe(tile._img, item, Math.max(tile.offsetWidth, tile.offsetHeight));
    }
    tile.classList.toggle('is-hidden', !!item.hidden);
    tile.setAttribute('aria-label', tileLabel(item));
    tile.querySelector('.media-overlay').replaceChildren(...overlay(item));
    tile.querySelector('.media-badges').replaceChildren(...badges(item));
  }

  // ---- the virtual list ---------------------------------------------------------

  const vlist = createVirtualList({
    count: 0,
    estimateSize: (i) => entryAt(i).e?.height ?? 0,
    render: renderEntry,
    release: releaseEntry,
    getKey: keyAt,
    indexOfKey,
    scroller: 'window',
    overscan: 800,
    measure: false,
    role: 'listbox',
    class: 'media-vlist',
    stickyTop: topbarHeight,
    resolveAnchor,
    onRange: () => onRange(),
  });
  vlist.el.setAttribute('aria-multiselectable', 'true');
  vlist.el.setAttribute('aria-label', opts.label ?? t('media.gridLabel'));
  body.append(vlist.el);
  scope.add(() => vlist.destroy());

  function relayoutAll() {
    const n = rebuild();
    vlist.invalidate(0, { count: n });
  }

  function relayoutSegment(s, keepOthers = true) {
    const before = source.segments.indexOf(s);
    const n = rebuild();
    vlist.invalidate(before < 0 ? 0 : bases[before], { count: n, keep: keepOthers ? (key) => !key.startsWith(`${s.key}|`) : undefined });
  }

  // ---- loading and eviction ------------------------------------------------------

  let loadingCount = 0;
  /**
   * Loads a segment. `auto` loads (started for the viewport) may be aborted when the
   * user scrolls far away; explicit ones (viewer, keyboard, restore) are not.
   */
  function loadSegment(s, { auto = false } = {}) {
    if (!auto) s.pinned = true;
    if (s.state === 'loaded' || s.promise) return s.promise ?? Promise.resolve(s);
    s.auto = auto;
    loadingCount += 1;
    return source.load(s).finally(() => {
      loadingCount -= 1;
      if (!destroyed) onRange();
    });
  }

  function wantedSegments() {
    const vp = vlist.viewport();
    const span = (vp.bottom - vp.top) * PREFETCH_SCREENS;
    const from = vlist.indexAtOffset(Math.max(0, vp.top - span));
    const to = vlist.indexAtOffset(vp.bottom + span);
    if (vlist.count === 0) return { first: 0, last: -1, center: 0 };
    return { first: segAt(from), last: segAt(to), center: segAt(vlist.indexAtOffset((vp.top + vp.bottom) / 2)) };
  }

  let rangeFrame = 0;
  function onRange() {
    if (rangeFrame || destroyed) return;
    rangeFrame = requestAnimationFrame(() => {
      rangeFrame = 0;
      if (destroyed) return;
      const segs = source.segments;
      const { first, last, center } = wantedSegments();
      // Load what the viewport needs, nearest first.
      const need = [];
      for (let k = first; k <= last && k < segs.length; k++) {
        if (segs[k].state === 'idle') need.push(k);
      }
      need.sort((a, b) => Math.abs(a - center) - Math.abs(b - center));
      for (const k of need) {
        if (loadingCount >= MAX_PARALLEL) break;
        loadSegment(segs[k], { auto: true });
      }
      // Retry revalidations of stale segments in view that failed (refresh, /changes).
      const now = performance.now();
      for (let k = first; k <= last && k < segs.length; k++) {
        const s = segs[k];
        if (s.state === 'loaded' && s.stale && !s.promise && now - (s.staleTry ?? 0) > 10000) source.load(s, { force: true });
      }
      // Abort loads that scrolled far away (fast scrubbing).
      for (let k = 0; k < segs.length; k++) {
        if (segs[k].state === 'loading' && segs[k].auto && !segs[k].pinned && (k < first - 2 || k > last + 2)) source.evict(segs[k]);
      }
      // Evict far segments when too much is held.
      if (source.loadedCount() > MAX_LOADED) {
        const loaded = [];
        const keep = viewer?.isOpen ? source.segmentOf(viewer.currentId) : null;
        for (let k = 0; k < segs.length; k++) {
          if (segs[k].state === 'loaded' && (k < first || k > last) && segs[k] !== keep) loaded.push(k);
        }
        loaded.sort((a, b) => Math.abs(b - center) - Math.abs(a - center));
        for (const k of loaded) {
          if (source.loadedCount() <= MAX_LOADED * 0.75) break;
          const s = segs[k];
          s.knownHeight = { width, height: entriesOf[k].reduce((a, e) => a + e.height, 0) };
          s.pinned = false;
          source.evict(s);
        }
      }
      updateSticky();
      saveAnchorSoon();
    });
  }

  scope.add(source.subscribe((ev) => {
    if (destroyed) return;
    if (ev.type === 'reset') {
      relayoutAll();
      return;
    }
    if (ev.type === 'segment') {
      const s = ev.segment;
      s.version = (s.version ?? 0) + 1;
      if (ev.state === 'loading') return;
      relayoutSegment(s, true);
      if (ev.state === 'loaded' && s.index === source.segments.length - 1 && !source.segmented) onRange();
      updateEmpty();
      if (ev.state === 'loaded') resolveReadyIfDone();
      return;
    }
    if (ev.type === 'items') {
      if (ev.geometry) {
        ev.segment.version = (ev.segment.version ?? 0) + 1;
        relayoutSegment(ev.segment, true);
      } else {
        for (const id of ev.ids) updateTile(id);
      }
    }
  }));

  // ---- width ---------------------------------------------------------------------

  const ro = new ResizeObserver(() => {
    const w = Math.floor(body.clientWidth);
    if (w > 0 && w !== width) {
      width = w;
      relayoutAll();
      onRange();
    }
  });
  ro.observe(body);
  scope.add(() => ro.disconnect());

  // ---- sticky header -------------------------------------------------------------

  function updateSticky() {
    if (group !== 'day' || vlist.count === 0) {
      sticky.hidden = true;
      return;
    }
    const vp = vlist.viewport();
    const i = vlist.indexAtOffset(vp.top + 1);
    const { s, e, k } = entryAt(i);
    if (!s) return;
    let label;
    if (e?.kind === 'ph' || !s.items) {
      label = monthLabel(s.month);
    } else {
      // The header of the run holding entry i.
      let j = i - bases[k];
      while (j >= 0 && entriesOf[k][j].kind !== 'hdr') j -= 1;
      label = j >= 0 ? dayLabel(entriesOf[k][j].day) : monthLabel(s.month);
    }
    // Hide while the real header is at the top (it is the same text).
    const atHeader = e?.kind === 'hdr' && vlist.offsetOf(i) >= vp.top - 4;
    sticky.hidden = vp.top <= 0 || atHeader;
    sticky.firstChild.textContent = label;
  }

  // ---- empty / status ---------------------------------------------------------------

  function updateEmpty() {
    const segs = source.segments;
    const none = segs.length === 0 || (source.complete && segs.every((s) => s.state === 'loaded' && s.items.length === 0));
    empty.hidden = !none;
    vlist.el.hidden = none;
    el.classList.toggle('is-empty', none);
  }

  // ---- selection -----------------------------------------------------------------

  let selFrame = 0;
  scope.add(selection.subscribe(() => {
    if (selFrame) return;
    selFrame = requestAnimationFrame(() => {
      selFrame = 0;
      for (const [id, tile] of tiles) {
        const on = selection.has(id);
        tile.classList.toggle('selected', on);
        tile.setAttribute('aria-selected', String(on));
      }
      for (const node of headers) syncHeader(node);
      if (!selection.size) selectMode = false;
      el.classList.toggle('selecting', selection.size > 0);
    });
  }));
  scope.add(() => cancelAnimationFrame(selFrame));

  /** Ordered list of loaded items between two (segment, index) positions. */
  async function itemsBetween(aId, bId) {
    const a = source.locate(aId);
    const b = source.locate(bId);
    if (!a || !b) return [bId];
    let [p, q] = [a, b];
    if (p.segment.index > q.segment.index || (p.segment === q.segment && p.index > q.index)) [p, q] = [q, p];
    const segs = source.segments;
    for (let k = p.segment.index + 1; k < q.segment.index; k++) {
      if (segs[k].state !== 'loaded') await loadSegment(segs[k]);
    }
    const ids = [];
    for (let k = p.segment.index; k <= q.segment.index; k++) {
      const s = segs[k];
      if (!s.items) continue;
      const from = k === p.segment.index ? p.index : 0;
      const to = k === q.segment.index ? q.index : s.items.length - 1;
      for (let j = from; j <= to; j++) ids.push(s.items[j].id);
      if (ids.length >= MAX_SELECTION) break;
    }
    return ids;
  }

  async function selectAll() {
    if (source.segmented && source.total > 0 && source.total <= MAX_SELECTION && source.loadedCount() === source.total) {
      const ids = [];
      for (const s of source.segments) for (const it of s.items ?? []) ids.push(it.id);
      selection.set(ids);
      announce(t('media.selected', { count: ids.length }));
      return;
    }
    status.textContent = t('media.selectingAll');
    try {
      const { ids, truncated } = await source.allIds(MAX_SELECTION, scope.signal);
      selection.set(ids);
      if (truncated) toast(t('media.selectLimit', { count: MAX_SELECTION }));
      announce(t('media.selected', { count: ids.length }));
    } catch (e) {
      toastError(e);
    } finally {
      status.textContent = '';
    }
  }

  // ---- pointer interaction ---------------------------------------------------------

  let pressTimer = 0;
  let pressed = null;
  let suppressClick = false;

  function tileOf(target) {
    return target instanceof Element ? target.closest('.media-tile') : null;
  }

  vlist.el.addEventListener('pointerdown', (e) => {
    // A long press may or may not be followed by a click: forget it on the next press.
    suppressClick = false;
    const tile = tileOf(e.target);
    if (!tile || e.pointerType !== 'touch') return;
    pressed = { tile, x: e.clientX, y: e.clientY };
    clearTimeout(pressTimer);
    pressTimer = setTimeout(() => {
      if (!pressed) return;
      const id = Number(pressed.tile.dataset.id);
      selectMode = true;
      selection.toggle(id);
      selection.anchor = id;
      suppressClick = true;
      navigator.vibrate?.(20);
      pressed = null;
    }, LONG_PRESS_MS);
  });
  const cancelPress = (e) => {
    if (!pressed) return;
    if (e.type === 'pointermove' && Math.hypot(e.clientX - pressed.x, e.clientY - pressed.y) < 10) return;
    clearTimeout(pressTimer);
    pressed = null;
  };
  vlist.el.addEventListener('pointermove', cancelPress, { passive: true });
  vlist.el.addEventListener('pointerup', cancelPress);
  vlist.el.addEventListener('pointercancel', cancelPress);
  vlist.el.addEventListener('contextmenu', (e) => {
    if (tileOf(e.target) && (selectMode || suppressClick)) e.preventDefault();
  });
  scope.add(() => clearTimeout(pressTimer));

  vlist.el.addEventListener('click', async (e) => {
    const tile = tileOf(e.target);
    if (!tile) return;
    e.preventDefault();
    if (suppressClick) {
      suppressClick = false;
      return;
    }
    const id = Number(tile.dataset.id);
    setFocus(id, false);
    const onCheck = e.target instanceof Element && e.target.closest('.media-check');
    if (e.shiftKey && selection.anchor !== null) {
      const ids = await itemsBetween(selection.anchor, id);
      if (e.ctrlKey || e.metaKey) selection.add(ids);
      else selection.set(ids);
      return;
    }
    if (e.ctrlKey || e.metaKey || onCheck || selectMode || selection.size > 0) {
      selection.toggle(id);
      selection.anchor = id;
      return;
    }
    selection.anchor = id;
    activate(id);
  });

  // Tiles can be dragged (selection or the one tile) when a media-drag handler is
  // registered (extensions.js registerMediaDrag; 8c drops them on events / tags).
  vlist.el.addEventListener('pointerdown', (e) => {
    const tile = tileOf(e.target);
    if (!tile || e.pointerType !== 'mouse') return;
    const d = mediaDragHandler();
    tile.draggable = !!d && (d.enabled ? !!d.enabled({ context }) : true);
  });
  vlist.el.addEventListener('dragstart', (e) => {
    const tile = tileOf(e.target);
    const d = mediaDragHandler();
    if (!tile || !d || !e.dataTransfer) return;
    const id = Number(tile.dataset.id);
    d.start({ ids: selection.has(id) ? selection.ids() : [id], dataTransfer: e.dataTransfer, context });
  });

  // Focus reaching a tile some other way (Tab, programmatic) makes it the keyboard focus.
  vlist.el.addEventListener('focusin', (e) => {
    const tile = tileOf(e.target);
    if (tile && Number(tile.dataset.id) !== focusId) setFocus(Number(tile.dataset.id), false);
  });

  vlist.el.addEventListener('dblclick', (e) => {
    const tile = tileOf(e.target);
    if (tile && selection.size > 0) activate(Number(tile.dataset.id));
  });

  function activate(id) {
    if (opts.viewer === false) return;
    if (typeof opts.viewer === 'function') {
      opts.viewer(source.item(id));
      return;
    }
    openViewer(id);
  }

  // ---- keyboard ------------------------------------------------------------------

  function setFocus(id, move = true) {
    const prev = focusId !== null ? tiles.get(focusId) : null;
    if (prev) {
      prev.tabIndex = -1;
      prev.classList.remove('focused');
    }
    focusId = id;
    const loc = source.locate(id);
    if (!loc) return;
    const idx = rowIndexOf(loc.segment.index, loc.index);
    if (move && idx >= 0) vlist.scrollToIndex(idx, { align: 'nearest' });
    const tile = tiles.get(id);
    if (tile) {
      tile.tabIndex = 0;
      tile.classList.add('focused');
      if (move) focus(tile);
    }
  }

  function firstVisibleId() {
    const vp = vlist.viewport();
    let i = vlist.indexAtOffset(vp.top + 1);
    for (let n = 0; n < 50 && i < vlist.count; n++, i++) {
      const { s, e } = entryAt(i);
      if (e?.kind === 'row') return s.items[e.start].id;
    }
    return null;
  }

  /** Neighbour item id in listing order (loads the next segment when needed). */
  async function step(id, delta) {
    const loc = source.locate(id);
    if (!loc) return null;
    let { segment: s, index } = loc;
    index += delta;
    const segs = source.segments;
    let k = s.index;
    while (index < 0 || index >= (s.items?.length ?? 0)) {
      k += delta < 0 ? -1 : 1;
      if (k < 0 || k >= segs.length) return null;
      s = segs[k];
      if (s.state !== 'loaded') await loadSegment(s);
      if (s.state !== 'loaded') return null;
      index = delta < 0 ? s.items.length - 1 : 0;
    }
    return s.items[index].id;
  }

  /** Item in the row above/below, nearest horizontally. */
  async function vertical(id, dir) {
    const loc = source.locate(id);
    if (!loc) return null;
    const k = loc.segment.index;
    const idx = rowIndexOf(k, loc.index);
    const cur = entryAt(idx).e;
    const x = cur.x[loc.index - cur.start] + cur.w[loc.index - cur.start] / 2;
    let i = idx + dir;
    while (i >= 0 && i < vlist.count) {
      const { s, e } = entryAt(i);
      if (e.kind === 'ph') {
        await loadSegment(s);
        const kk = segByKey.get(s.key);
        if (kk === undefined || source.segments[kk].state !== 'loaded') return null;
        // Continue inside the just-loaded segment, from the side we entered it.
        i = dir < 0 ? bases[kk + 1] - 1 : bases[kk];
        continue;
      }
      if (e.kind === 'row') {
        let best = e.start;
        for (let j = e.start; j < e.end; j++) {
          const cx = e.x[j - e.start] + e.w[j - e.start] / 2;
          const bx = e.x[best - e.start] + e.w[best - e.start] / 2;
          if (Math.abs(cx - x) < Math.abs(bx - x)) best = j;
        }
        return s.items[best].id;
      }
      i += dir;
    }
    return null;
  }

  async function page(id, dir) {
    const vp = vlist.viewport();
    const loc = source.locate(id);
    if (!loc) return null;
    const idx = rowIndexOf(loc.segment.index, loc.index);
    const y = vlist.offsetOf(idx) + dir * (vp.bottom - vp.top);
    let i = vlist.indexAtOffset(Math.max(0, y));
    for (let n = 0; n < 50 && i >= 0 && i < vlist.count; n++, i += dir > 0 ? 1 : -1) {
      const { s, e } = entryAt(i);
      if (e.kind === 'ph') {
        await loadSegment(s);
        i = vlist.indexAtOffset(Math.max(0, y)) - (dir > 0 ? 1 : -1);
        continue;
      }
      if (e.kind === 'row') return s.items[e.start].id;
    }
    return null;
  }

  async function edgeId(last) {
    const segs = source.segments.filter((s) => s.count > 0);
    if (!segs.length) return null;
    const s = last ? segs[segs.length - 1] : segs[0];
    await loadSegment(s);
    if (!s.items?.length) return null;
    return last ? s.items[s.items.length - 1].id : s.items[0].id;
  }

  const gridFocused = () => el.contains(document.activeElement) || document.activeElement === document.body || document.activeElement?.tagName === 'H1';
  const viewerOpen = () => !!viewer?.isOpen;

  async function moveFocus(e, finder) {
    if (viewerOpen() || !gridFocused()) return false;
    const from = focusId !== null && source.locate(focusId) ? focusId : firstVisibleId();
    if (from === null) return false;
    const to = focusId === null || !source.locate(focusId) ? from : await finder(from);
    if (to === null) return true;
    setFocus(to);
    if (e.shiftKey) {
      const anchorId = selection.anchor ?? from;
      selection.anchor = anchorId;
      selection.set(await itemsBetween(anchorId, to));
    }
    return true;
  }

  const G = 'media.shortcuts.group';
  const reg = (combo, fn, description, extra = {}) => scope.add(shortcut(combo, (e) => {
    if (viewerOpen()) return false;
    return fn(e);
  }, { description, group: G, ...extra }));
  const nav = (combo, finder, description) => reg(combo, (e) => {
    moveFocus(e, finder);
    return gridFocused();
  }, description);
  nav('ArrowRight', (id) => step(id, 1), 'media.shortcuts.next');
  nav('ArrowLeft', (id) => step(id, -1), 'media.shortcuts.prev');
  nav('ArrowDown', (id) => vertical(id, 1), 'media.shortcuts.down');
  nav('ArrowUp', (id) => vertical(id, -1), 'media.shortcuts.up');
  nav('shift+ArrowRight', (id) => step(id, 1), 'media.shortcuts.extend');
  nav('shift+ArrowLeft', (id) => step(id, -1));
  nav('shift+ArrowDown', (id) => vertical(id, 1));
  nav('shift+ArrowUp', (id) => vertical(id, -1));
  nav('PageDown', (id) => page(id, 1), 'media.shortcuts.pageDown');
  nav('PageUp', (id) => page(id, -1), 'media.shortcuts.pageUp');
  nav('Home', () => edgeId(false), 'media.shortcuts.home');
  nav('End', () => edgeId(true), 'media.shortcuts.end');
  reg('Enter', () => {
    if (focusId === null || !tiles.has(focusId) || !gridFocused()) return false;
    activate(focusId);
    return true;
  }, 'media.shortcuts.open');
  reg(' ', () => {
    if (focusId === null || !gridFocused()) return false;
    selection.toggle(focusId);
    selection.anchor = focusId;
    return true;
  }, 'media.shortcuts.toggle');
  reg('mod+a', () => {
    selectAll();
    return true;
  }, 'media.shortcuts.selectAll');
  reg('mod+shift+a', () => {
    selection.clear();
    return true;
  }, 'media.shortcuts.selectNone');
  reg('Escape', () => {
    if (!selection.size) return false;
    selection.clear();
    announce(t('media.selectionCleared'));
    return true;
  }, 'media.shortcuts.clear');

  /** Ids a keyboard action applies to: the selection, else the focused item. */
  const targetIds = () => (selection.size ? selection.ids() : focusId !== null ? [focusId] : []);
  const runOn = (fn) => () => {
    const ids = targetIds();
    if (!ids.length || !canEdit()) return false;
    apply(fn(ids)).catch(toastError);
    return true;
  };
  if (context !== 'trash') {
    for (let r = 0; r <= 5; r++) reg(String(r), runOn((ids) => actions.setRating(api, ids, r)), r === 0 ? 'media.shortcuts.rate0' : r === 1 ? 'media.shortcuts.rate' : undefined);
    reg('9', runOn((ids) => actions.setRating(api, ids, -1)), 'media.shortcuts.reject');
    // Shotwell: `>` / `<` move each item one rating step from its own rating.
    // Steps are queued so quick repeated presses start from the previous result.
    const ratingOf = (id) => source.item(id)?.rating;
    let ratingSteps = Promise.resolve();
    const step = (delta) => (ids) => {
      const p = ratingSteps.then(() => actions.adjustRating(api, ids, delta, ratingOf, apply, source.filters));
      ratingSteps = p.catch(() => {});
      return p;
    };
    reg('>', runOn(step(1)), 'media.shortcuts.rateUp');
    reg('<', runOn(step(-1)), 'media.shortcuts.rateDown');
    // Shotwell: Ctrl+D duplicate, Shift+Delete remove from library, F2 / F3 title / comment.
    const bulkKey = (combo, id, description) => reg(combo, () => {
      const ids = targetIds();
      if (!ids.length || !canEdit()) return false;
      const def = listBulkActions().find((a) => a.id === id);
      if (!def || (def.role && !hasRole(def.role))) return false;
      runBulkAction(def, bulkCtx(ids)).catch(toastError);
      return true;
    }, description);
    bulkKey('mod+d', 'media.duplicate', 'media.shortcuts.duplicate');
    bulkKey('shift+Delete', 'media.remove', 'media.shortcuts.remove');
    bulkKey('F2', 'media.title', 'media.shortcuts.editTitle');
    bulkKey('F3', 'media.comment', 'media.shortcuts.editComment');
    reg('mod+g', runOn((ids) => {
      const allFlagged = ids.every((id) => source.item(id)?.flagged);
      return actions.setFlagged(api, ids, !allFlagged);
    }), 'media.shortcuts.flag');
    reg('Delete', () => {
      const ids = targetIds();
      if (!ids.length || !canEdit()) return false;
      const def = listBulkActions().find((a) => a.id === 'media.trash');
      runBulkAction(def, bulkCtx(ids)).catch(toastError);
      return true;
    }, 'media.shortcuts.trash');
    reg('mod+shift+d', () => {
      const ids = targetIds();
      if (!ids.length || !canEdit()) return false;
      const def = listBulkActions().find((a) => a.id === 'media.date');
      runBulkAction(def, bulkCtx(ids)).catch(toastError);
      return true;
    }, 'media.shortcuts.date');
  }
  if (context === 'library' && hasRole('admin')) {
    reg('mod+h', runOn((ids) => actions.setHidden(api, ids, true)), 'media.shortcuts.hide');
  }

  // ---- applying action results ------------------------------------------------------

  async function apply(promise) {
    const r = (await promise) ?? {};
    const changed = r.changed ?? [];
    const now = Date.now();
    for (const id of [...changed, ...(r.removed ?? [])]) recentLocal.set(id, now);
    if (r.patch) {
      for (const id of changed) source.patchItem(id, r.patch);
    }
    const gone = new Set(r.removed ?? []);
    for (const id of changed) {
      const it = source.item(id);
      if (it && !source.matches(it)) gone.add(id);
    }
    if (gone.size) {
      // The viewer looks for a neighbour while the items are still in the listing.
      if (viewer?.isOpen) await viewer.removed([...gone]);
      source.removeItems([...gone]);
      selection.remove([...gone]);
    }
    if (r.reload) {
      refresh();
    } else if (!r.patch && changed.length) {
      // Changed by an action that did not say how (tags, rotation, …): re-read.
      if (changed.length > 200) refresh();
      else rereadItems(changed.filter((id) => !gone.has(id)));
    }
    return r;
  }

  /** Re-reads summaries of loaded items (MediaDetail ⊇ MediaSummary). */
  async function rereadItems(ids) {
    const queue = ids.filter((id) => source.locate(id));
    const worker = async () => {
      while (queue.length && !destroyed) {
        const id = queue.shift();
        try {
          const d = await api.get(`/media/${id}`);
          if (destroyed) return;
          const next = source.patchItem(id, d);
          if (next && source.matches(next) && viewer?.isOpen && viewer.currentId === id) viewer.refresh();
          if (next && !source.matches(next)) {
            if (viewer?.isOpen) await viewer.removed([id]);
            source.removeItems([id]);
            selection.remove([id]);
          } else if (next && source.opaqueFilters) {
            const s = source.segmentOf(id);
            if (s) reloadSegment(s);
          }
        } catch (e) {
          if (e?.code === 'not_found') source.removeItems([id]);
        }
      }
    };
    await Promise.all([worker(), worker(), worker(), worker()]);
  }

  function bulkCtx(ids) {
    return {
      ids,
      api,
      selection,
      source,
      context,
      apply,
      undo: (x) => apply(Promise.resolve(x)).then(() => refresh()),
    };
  }

  // ---- bulk bar --------------------------------------------------------------------

  if (opts.bulk !== false) {
    const bar = createBulkBar({ selection, source, context, makeContext: bulkCtx, onSelectAll: selectAll });
    scope.own(bar);
    el.append(bar.el);
  }

  // ---- scrubber ----------------------------------------------------------------------

  let scrubber = null;
  if (opts.scrubber && source.segmented) {
    scrubber = createScrubber();
    el.append(scrubber.el);
  }

  function createScrubber() {
    const marks = h('div', { class: 'scrubber-marks', 'aria-hidden': 'true' });
    const thumb = h('div', { class: 'scrubber-thumb', 'aria-hidden': 'true' });
    const bubble = h('div', { class: 'scrubber-bubble', hidden: true, 'aria-hidden': 'true' });
    const track = h('div', {
      class: 'scrubber',
      role: 'slider',
      tabindex: '0',
      'aria-label': t('media.scrubber'),
      'aria-orientation': 'vertical',
      'aria-valuemin': '0',
      'aria-valuemax': '0',
      'aria-valuenow': '0',
      dataset: { testid: 'scrubber' },
    }, marks, thumb, bubble);
    let monthPos = []; // [{ key, y (0..1), first }]
    let dragging = false;
    let frame = 0;

    function rebuildMarks() {
      const total = vlist.totalSize();
      const ms = source.months;
      monthPos = ms.map((m) => ({ key: m.key, first: m.first, y: total > 0 ? vlist.offsetOf(bases[m.first]) / total : 0 }));
      track.setAttribute('aria-valuemax', String(Math.max(0, ms.length - 1)));
      const hgt = track.clientHeight || 400;
      let lastYearY = -Infinity;
      let lastYear = null;
      const nodes = [];
      for (const m of monthPos) {
        const year = m.key ? m.key.slice(0, 4) : null;
        const py = m.y * hgt;
        if (year !== lastYear) {
          lastYear = year;
          if (py - lastYearY >= 16) {
            nodes.push(h('span', { class: 'scrubber-year', style: { '--y': `${py}px` } }, year ?? '—'));
            lastYearY = py;
            continue;
          }
        }
        nodes.push(h('span', { class: 'scrubber-dot', style: { '--y': `${py}px` } }));
      }
      // Bound the number of marks (decades of months on a short screen).
      marks.replaceChildren(...(nodes.length > 400 ? nodes.filter((n) => n.classList.contains('scrubber-year')) : nodes));
      sync();
    }

    function monthAtFraction(f) {
      let best = 0;
      for (let i = 0; i < monthPos.length; i++) if (monthPos[i].y <= f + 1e-9) best = i;
      return best;
    }

    function sync() {
      const total = vlist.totalSize();
      const vp = vlist.viewport();
      const f = total > 0 ? Math.min(1, Math.max(0, vp.top / total)) : 0;
      thumb.style.setProperty('--y', `${f * (track.clientHeight || 0)}px`);
      const i = monthAtFraction(f);
      const m = monthPos[i];
      if (m) {
        track.setAttribute('aria-valuenow', String(i));
        track.setAttribute('aria-valuetext', monthLabel(m.key));
      }
    }

    function jumpToMonth(i) {
      const m = monthPos[Math.max(0, Math.min(monthPos.length - 1, i))];
      if (!m) return;
      vlist.scrollToIndex(bases[m.first], { align: 'start' });
      showBubble(monthLabel(m.key), m.y);
      onRange();
    }

    function jumpToFraction(f) {
      const total = vlist.totalSize();
      const vp = vlist.viewport();
      vlist.scrollToOffset(Math.max(0, f * total - 0 * (vp.bottom - vp.top)));
      const m = monthPos[monthAtFraction(f)];
      if (m) showBubble(monthLabel(m.key), f);
      onRange();
    }

    let bubbleTimer = 0;
    function showBubble(text, f) {
      bubble.textContent = text;
      bubble.style.setProperty('--y', `${f * (track.clientHeight || 0)}px`);
      bubble.hidden = false;
      clearTimeout(bubbleTimer);
      bubbleTimer = setTimeout(() => {
        if (!dragging) bubble.hidden = true;
      }, 900);
    }

    const fractionOf = (e) => {
      const r = track.getBoundingClientRect();
      return Math.min(1, Math.max(0, (e.clientY - r.top) / Math.max(1, r.height)));
    };
    track.addEventListener('pointerdown', (e) => {
      dragging = true;
      track.setPointerCapture(e.pointerId);
      track.classList.add('dragging');
      jumpToFraction(fractionOf(e));
      e.preventDefault();
    });
    track.addEventListener('pointermove', (e) => {
      if (dragging) {
        jumpToFraction(fractionOf(e));
      } else if (e.pointerType === 'mouse') {
        const m = monthPos[monthAtFraction(fractionOf(e))];
        if (m) showBubble(monthLabel(m.key), fractionOf(e));
      }
    });
    const end = () => {
      dragging = false;
      track.classList.remove('dragging');
    };
    track.addEventListener('pointerup', end);
    track.addEventListener('pointercancel', end);
    track.addEventListener('keydown', (e) => {
      const cur = Number(track.getAttribute('aria-valuenow')) || 0;
      let next = null;
      if (e.key === 'ArrowDown' || e.key === 'ArrowRight') next = cur + 1;
      else if (e.key === 'ArrowUp' || e.key === 'ArrowLeft') next = cur - 1;
      else if (e.key === 'PageDown') next = cur + 12;
      else if (e.key === 'PageUp') next = cur - 12;
      else if (e.key === 'Home') next = 0;
      else if (e.key === 'End') next = monthPos.length - 1;
      if (next === null) return;
      e.preventDefault();
      e.stopPropagation();
      jumpToMonth(next);
    });

    const onScroll = () => {
      if (!frame) frame = requestAnimationFrame(() => {
        frame = 0;
        sync();
      });
    };
    window.addEventListener('scroll', onScroll, { passive: true });
    let marksFrame = 0;
    const scheduleMarks = () => {
      if (!marksFrame) marksFrame = requestAnimationFrame(() => {
        marksFrame = 0;
        rebuildMarks();
      });
    };
    const ro2 = new ResizeObserver(scheduleMarks);
    ro2.observe(track);
    return {
      el: track,
      rebuild: scheduleMarks,
      jumpToMonth,
      destroy() {
        window.removeEventListener('scroll', onScroll);
        ro2.disconnect();
        cancelAnimationFrame(frame);
        cancelAnimationFrame(marksFrame);
        clearTimeout(bubbleTimer);
      },
    };
  }
  if (scrubber) {
    scope.own(scrubber);
    scope.add(source.subscribe(() => scrubber.rebuild()));
  }

  // ---- scroll anchor for Back navigation ----------------------------------------------

  const anchorKey = () => `gallery.grid.anchor.${opts.restoreKey ?? history.state?.key ?? ''}`;
  let saveTimer = 0;
  function saveAnchorSoon() {
    if (saveTimer || destroyed || viewerOpen()) return;
    saveTimer = setTimeout(() => {
      saveTimer = 0;
      if (destroyed) return;
      const id = firstVisibleId();
      const loc = id !== null ? source.locate(id) : null;
      if (!loc) return;
      const idx = rowIndexOf(loc.segment.index, loc.index);
      const vp = vlist.viewport();
      try {
        sessionStorage.setItem(anchorKey(), JSON.stringify({ seg: loc.segment.key, id, delta: vp.top - vlist.offsetOf(idx), top: vp.top <= 0 }));
      } catch {
        // ignore
      }
    }, 300);
  }
  scope.add(() => clearTimeout(saveTimer));
  const onWinScroll = () => saveAnchorSoon();
  window.addEventListener('scroll', onWinScroll, { passive: true });
  scope.add(() => window.removeEventListener('scroll', onWinScroll));

  async function restoreAnchor() {
    let a = null;
    try {
      a = JSON.parse(sessionStorage.getItem(anchorKey()) ?? 'null');
    } catch {
      a = null;
    }
    if (!a || a.top) return false;
    const k = segByKey.get(a.seg);
    if (k === undefined) return false;
    const s = source.segments[k];
    await loadSegment(s);
    if (destroyed) return false;
    const loc = source.locate(a.id);
    if (!loc) return false;
    const go = () => {
      if (destroyed) return;
      const l = source.locate(a.id);
      if (!l) return;
      const idx = rowIndexOf(l.segment.index, l.index);
      if (idx >= 0) vlist.scrollToOffset(vlist.offsetOf(idx) + (Number(a.delta) || 0));
    };
    // The layout needs the grid's width (known once mounted) and the router scrolls
    // right after it mounts the view: restore after both.
    const later = () => requestAnimationFrame(() => requestAnimationFrame(go));
    if (el.isConnected) later();
    else scope.add(bus.once('route:changed', later));
    return true;
  }

  // ---- viewer ---------------------------------------------------------------------------

  let viewer = null;
  let viewerPushed = false;
  let backPending = null; // the history.back() closing the viewer, until it landed

  function ensureViewer() {
    if (viewer) return viewer;
    viewer = createViewer({
      api,
      source,
      context,
      loadSegment,
      step,
      apply,
      onNavigate: (id) => {
        // Moving inside the viewer replaces the entry: Back closes the viewer.
        ctx.navigate(viewerUrl(id), { replace: true });
      },
      onClose: () => closeViewerUrl(),
      // Undo of a trash from the viewer: the item has to come back into the listing.
      onRefresh: () => refresh(),
    });
    scope.own(viewer);
    return viewer;
  }

  function openViewer(id) {
    // A click right after closing: the close's Back traversal must land first, or it
    // would undo this push (and leave the grid instead of the newly opened item).
    if (backPending) {
      backPending.then(() => {
        if (!destroyed) openViewer(id);
      });
      return;
    }
    viewerPushed = true;
    ctx.navigate(viewerUrl(id));
  }

  function closeViewerUrl() {
    if (viewerPushed) {
      viewerPushed = false;
      const p = goBack().finally(() => {
        if (backPending === p) backPending = null;
      });
      backPending = p;
    } else {
      ctx.navigate(viewerUrl(null), { replace: true });
    }
  }

  function syncViewer(q) {
    const raw = q.get('view');
    const id = raw && /^\d+$/.test(raw) ? Number(raw) : null;
    if (id) {
      ensureViewer().show(id);
    } else if (viewer?.isOpen) {
      const last = viewer.currentId;
      viewer.hide();
      viewerPushed = false;
      // Bring the last viewed item into view in the grid.
      setTimeout(() => {
        if (destroyed || last === null) return;
        const loc = source.locate(last);
        if (!loc) return;
        const idx = rowIndexOf(loc.segment.index, loc.index);
        if (idx >= 0) vlist.scrollToIndex(idx, { align: 'nearest' });
        setFocus(last, true);
      }, 0);
    }
  }

  // ---- live updates -----------------------------------------------------------------------

  if (opts.live !== false) {
    scope.add(followChanges(({ media, reset }) => {
      if (destroyed) return;
      if (reset) {
        refresh();
        return;
      }
      const now = Date.now();
      const updates = [];
      const outside = [];
      let structural = false;
      for (const [id, op] of media) {
        if ((recentLocal.get(id) ?? 0) > now - 30000) continue;
        if (op === 'update' && source.locate(id)) updates.push(id);
        else if (op === 'update') outside.push(id);
        else if (op === 'delete') {
          if (source.locate(id)) {
            if (viewer?.isOpen) viewer.removed([id]).finally(() => source.removeItems([id]));
            else source.removeItems([id]);
          }
          structural = true;
        } else if (op === 'insert') structural = true;
      }
      if (structural || updates.length > 100 || outside.length > 20) {
        refresh();
        return;
      }
      // Filters the client cannot check (tags, people, …) re-read the segment.
      rereadItems(updates);
      // Items not shown may have entered the listing (trashed, restored, flagged
      // elsewhere — trashing is an `update`): re-read the loaded segment of their
      // day. (Unloaded segments read fresh data when they load; linear listings
      // have no day index — their pages are re-read on the next refresh.)
      if (outside.length && source.segmented) enterItems(outside);
    }));
  }
  scope.add(bus.on('media:changed', ({ ids } = {}) => {
    const now = Date.now();
    for (const id of ids ?? []) recentLocal.set(id, now);
  }));

  async function enterItems(ids) {
    let structural = false;
    for (const id of ids) {
      if (destroyed) return;
      try {
        const d = await api.get(`/media/${id}`);
        if (!source.matches(d) && !source.opaqueFilters) continue;
        const s = source.segmentForDay(dayOf(d));
        if (!s) structural = true; // a day the buckets did not have
        else if (s.state === 'loaded') reloadSegment(s);
      } catch {
        // Gone or not visible to this user.
      }
    }
    if (structural && !destroyed) refresh();
  }

  function reloadSegment(s) {
    if (s.state === 'loaded') source.load(s, { force: true });
    else loadSegment(s);
  }

  let refreshing = null;
  /** Re-reads the buckets and the loaded segments; what is on screen stays meanwhile. */
  async function refresh() {
    if (refreshing) return refreshing;
    refreshing = (async () => {
      const heights = new Map(source.segments.map((s, k) => [s.key, { width, height: (entriesOf[k] ?? []).reduce((a, e) => a + e.height, 0) }]));
      await source.init();
      for (const s of source.segments) {
        if (s.state !== 'loaded' && heights.has(s.key)) s.knownHeight = heights.get(s.key);
      }
      relayoutAll();
      for (const s of source.segments) {
        if (!s.stale) continue;
        source.load(s, { force: true });
      }
      updateEmpty();
      onRange();
    })().catch(toastError).finally(() => {
      refreshing = null;
    });
    return refreshing;
  }

  // ---- startup --------------------------------------------------------------------------

  let readyResolve;
  const ready = new Promise((r) => {
    readyResolve = r;
  });
  let readyDone = false;
  function resolveReadyIfDone() {
    if (readyDone) return;
    const { first, last } = wantedSegments();
    const segs = source.segments;
    for (let k = first; k <= Math.min(last, first + 1) && k < segs.length; k++) {
      if (segs[k].state === 'loading' || segs[k].state === 'idle') return;
    }
    readyDone = true;
    el.dataset.ready = 'true';
    readyResolve();
  }

  const initial = ctx.query;
  let latestQuery = ctx.query;
  (async () => {
    try {
      // The change feed's start position first: changes after it are followed.
      if (opts.live !== false) await changesReady();
      if (destroyed) return;
      await source.init();
    } catch (e) {
      if (destroyed) return;
      el.dataset.ready = 'error';
      body.replaceChildren(h('div', { class: 'notice notice-error' }, errorMessage(e),
        h('button', { type: 'button', on: { click: () => location.reload() } }, t('common.retry'))));
      readyDone = true;
      readyResolve();
      return;
    }
    if (destroyed) return;
    width = Math.floor(body.clientWidth) || width;
    relayoutAll();
    updateEmpty();
    await restoreAnchor();
    onRange();
    if (!source.segments.length) {
      readyDone = true;
      el.dataset.ready = 'true';
      readyResolve();
    }
    syncViewer(latestQuery);
  })();

  const instance = {
    el,
    ready,
    source,
    selection,
    get vlist() {
      return vlist;
    },
    get viewer() {
      return viewer;
    },
    /** Router update hook: true when handled (only `view` changed). */
    update(next) {
      const strip = (q) => {
        const p = new URLSearchParams(q);
        p.delete('view');
        p.sort();
        return p.toString();
      };
      if (strip(next.query) !== strip(initial)) return false;
      latestQuery = next.query;
      syncViewer(next.query);
      return true;
    },
    refresh,
    /** Loads a segment and keeps it from being aborted (tests, deep links). */
    loadSegment: (s) => loadSegment(s),
    scrollToId(id, { align = 'center' } = {}) {
      const loc = source.locate(id);
      if (!loc) return false;
      const idx = rowIndexOf(loc.segment.index, loc.index);
      if (idx < 0) return false;
      vlist.scrollToIndex(idx, { align });
      return true;
    },
    focusId(id) {
      setFocus(id, true);
    },
    jumpToMonth(key) {
      const i = source.months.findIndex((m) => m.key === key);
      if (i >= 0 && scrubber) scrubber.jumpToMonth(i);
      else if (i >= 0) vlist.scrollToIndex(bases[source.months[i].first]);
    },
    destroy() {
      if (destroyed) return;
      destroyed = true;
      cancelAnimationFrame(rangeFrame);
      scope.dispose();
    },
  };
  // Test hook (smoke tests read DOM bounds and loader counters).
  el._grid = instance;
  el._loader = loader;
  return instance;
}

function clock(ms) {
  const s = Math.round(ms / 1000);
  const m = Math.floor(s / 60);
  const hh = Math.floor(m / 60);
  const ss = String(s % 60).padStart(2, '0');
  return hh ? `${hh}:${String(m % 60).padStart(2, '0')}:${ss}` : `${m}:${ss}`;
}

