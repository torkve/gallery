// Events: cover cards grouped by year and month (virtualised), name filter (?q=),
// newest or oldest first (remembered per browser), multi-select merge, a "No event"
// bucket, and media drops onto a card.

import { createPager } from '../../core/api.js';
import { h } from '../../core/dom.js';
import { getLang, t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { hasRole } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { toastError } from '../../core/ui/toast.js';
import { createVirtualList } from '../../core/virtual-list.js';
import { createThumbLoader } from '../../media/thumbs.js';
import { mediaDropTarget } from '../organize/dnd.js';
import { eventDateRange, eventLabel } from '../organize/pickers.js';
import { mergeEvents, moveToEventId } from './actions.js';
import './strings.js';

const PAGE = 200;
const CARD_MIN = 220;
const CARD_MIN_PHONE = 150;
const ROW_H = 260;
const ROW_H_PHONE = 210;
const HEAD_H = 44;
const ORDER_KEY = 'gallery.events.order';

/** The remembered listing direction: 'desc' (newest first, the default) or 'asc'. */
function loadOrder() {
  try {
    return localStorage.getItem(ORDER_KEY) === 'asc' ? 'asc' : 'desc';
  } catch {
    return 'desc';
  }
}

function saveOrder(order) {
  try {
    if (order === 'asc') localStorage.setItem(ORDER_KEY, 'asc');
    else localStorage.removeItem(ORDER_KEY);
  } catch {
    // storage unavailable: the choice lasts for this view only
  }
}

function monthKey(ev) {
  if (!ev.start) return null;
  const d = new Date(ev.start);
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}`;
}

function monthLabel(key) {
  const [y, m] = key.split('-').map(Number);
  return new Intl.DateTimeFormat(getLang(), { month: 'long' }).format(new Date(y, m - 1, 1));
}

export default async function EventsView(ctx) {
  const editor = hasRole('editor');
  const scope = ctx.scope;
  let q = ctx.query.get('q') ?? '';
  let order = loadOrder();
  let events = [];
  let pager = null;
  let generation = 0; // bumped by reset/refresh: answers for an older listing are dropped
  let rows = [];
  let columns = 4;
  const selected = new Map(); // id → event
  const loader = scope.own(createThumbLoader({ rootMargin: '600px' }));

  const title = h('h1', null, t('nav.events'));
  const countEl = h('span', { class: 'muted', role: 'status' });
  const search = h('input', { type: 'search', value: q, placeholder: t('events.filter'), 'aria-label': t('events.filter'), class: 'events-filter', dataset: { testid: 'events-filter' } });
  const mergeBtn = h('button', { type: 'button', hidden: true, dataset: { action: 'merge-events' } }, icon('events'), h('span', null, ''));
  const orderBtn = h('button', { type: 'button', class: 'events-order', dataset: { testid: 'events-order' } });
  const showOrder = () => {
    orderBtn.dataset.order = order;
    orderBtn.title = t(`events.order.${order}.hint`);
    orderBtn.replaceChildren(h('span', { 'aria-hidden': 'true' }, order === 'desc' ? '↓' : '↑'), ' ', h('span', null, t(`events.order.${order}`)));
  };
  showOrder();
  const clearBtn = h('button', { type: 'button', hidden: true, class: 'icon-button', 'aria-label': t('events.clearSelection'), title: t('events.clearSelection') }, icon('close'));
  const listHost = h('div', { class: 'events-list' });
  const empty = h('p', { class: 'muted events-empty', hidden: true }, t('events.empty'));
  const more = h('p', { class: 'muted small events-more', hidden: true }, t('common.loading'));

  const noEvent = h('a', { class: 'card event-bucket', href: '/events/none', dataset: { testid: 'no-event' } },
    icon('events'), h('span', null, h('strong', null, t('events.noEvent.title')), h('span', { class: 'muted small' }, t('events.noEvent.hint'))));

  function updateSelectionUi() {
    const n = selected.size;
    mergeBtn.hidden = !editor || n < 2;
    clearBtn.hidden = !editor || n === 0;
    mergeBtn.lastChild.textContent = t('events.merge.button', { count: n });
  }

  function card(ev) {
    const img = h('img', { class: 'event-card-cover', alt: '', loading: 'lazy', decoding: 'async' });
    const cover = ev.primary_media_id
      ? h('div', { class: 'event-card-media' }, img)
      : h('div', { class: 'event-card-media event-card-nocover' }, icon('events'));
    if (ev.primary_media_id) loader.observe(img, { id: ev.primary_media_id }, CARD_MIN);
    const check = editor ? h('input', {
      type: 'checkbox',
      class: 'event-card-check',
      checked: selected.has(ev.id),
      'aria-label': t('events.select', { name: eventLabel(ev) }),
      on: {
        change: (e) => {
          if (e.target.checked) selected.set(ev.id, ev);
          else selected.delete(ev.id);
          el.classList.toggle('selected', e.target.checked);
          updateSelectionUi();
        },
      },
    }) : null;
    const el = h('article', { class: ['event-card', selected.has(ev.id) && 'selected'], dataset: { eventId: ev.id } },
      h('a', { class: 'event-card-link', href: `/events/${ev.id}` },
        cover,
        h('div', { class: 'event-card-body' },
          h('h3', { class: 'event-card-name' }, eventLabel(ev)),
          h('p', { class: 'muted small' }, ev.name ? eventDateRange(ev) : ''),
          h('p', { class: 'small' }, t('events.count.items', { count: ev.media_count })))),
      check);
    if (editor) {
      // (events:changed from the move refreshes the cards.)
      const off = mediaDropTarget(el, (ids) => moveToEventId(ctx.api, ids, ev).catch(toastError));
      el._off = off;
    }
    return el;
  }

  function buildRows() {
    rows = [];
    let year = null;
    let month = undefined;
    let pending = [];
    const flush = () => {
      for (let i = 0; i < pending.length; i += columns) rows.push({ type: 'cards', events: pending.slice(i, i + columns) });
      pending = [];
    };
    const monthCounts = new Map();
    for (const ev of events) {
      const k = monthKey(ev) ?? 'none';
      monthCounts.set(k, (monthCounts.get(k) ?? 0) + 1);
    }
    for (const ev of events) {
      const k = monthKey(ev);
      const y = k ? k.slice(0, 4) : null;
      if (k !== month) {
        flush();
        if (y !== year) {
          year = y;
          rows.push({ type: 'year', label: y ?? t('events.undated'), key: `y-${y}` });
        }
        month = k;
        if (k) rows.push({ type: 'month', label: monthLabel(k), count: monthCounts.get(k), key: `m-${k}` });
      }
      pending.push(ev);
    }
    flush();
  }

  function renderRow(i) {
    const r = rows[i];
    if (!r) return h('div');
    if (r.type === 'year') return h('h2', { class: 'events-year', role: 'listitem' }, r.label);
    if (r.type === 'month') {
      return h('h3', { class: 'events-month', role: 'listitem' }, r.label,
        h('span', { class: 'muted small' }, ` · ${t('events.count.events', { count: r.count })}`));
    }
    return h('div', { class: 'events-row', role: 'listitem', style: { '--cols': String(columns) } }, r.events.map(card));
  }

  function releaseRow(i, node) {
    for (const img of node.querySelectorAll('img')) loader.unobserve(img);
    for (const c of node.querySelectorAll('.event-card')) c._off?.();
  }

  const phone = () => window.matchMedia('(max-width: 760px)').matches;
  const list = createVirtualList({
    count: 0,
    scroller: 'window',
    estimateSize: (i) => (rows[i]?.type === 'cards' ? (phone() ? ROW_H_PHONE : ROW_H) : HEAD_H),
    render: renderRow,
    release: releaseRow,
    getKey: (i) => {
      const r = rows[i];
      return r ? (r.type === 'cards' ? `c-${r.events[0].id}` : r.key) : `x-${i}`;
    },
    stickyTop: () => document.querySelector('.topbar')?.getBoundingClientRect().height ?? 0,
    onRange: ({ end }) => {
      if (pager && !pager.done && end >= rows.length - 3) loadMore();
    },
    role: 'list',
    class: 'events-vlist',
  });
  scope.own(list);
  listHost.append(list.el);

  function relayout() {
    const w = listHost.clientWidth || 800;
    const min = phone() ? CARD_MIN_PHONE : CARD_MIN;
    const cols = Math.max(1, Math.floor((w + 12) / (min + 12)));
    if (cols !== columns || rows.length === 0) columns = cols;
    buildRows();
    list.setCount(rows.length);
    list.invalidate(0);
  }

  async function loadMore() {
    if (!pager || pager.done || pager.loading) return;
    const gen = generation;
    const p = pager;
    more.hidden = false;
    try {
      const items = await p.more();
      if (gen !== generation || p !== pager) return; // the listing was reset/refreshed meanwhile
      events.push(...items);
      relayout();
      countEl.textContent = pager.done ? t('events.count.events', { count: events.length }) : t('events.count.eventsMore', { count: events.length });
      empty.hidden = events.length > 0;
    } catch (e) {
      // No automatic retry: the next scroll near the end (or a refresh) tries again.
      toastError(e);
      return;
    } finally {
      more.hidden = true;
    }
    if (ctx.signal.aborted || scope.disposed) return;
    // A short first page may not fill the screen.
    const { end } = list.visibleRange();
    if (!pager.done && end >= rows.length - 3) loadMore();
  }

  async function reset() {
    generation += 1;
    pager = createPager(ctx.api, '/events', { query: { limit: PAGE, q: q || undefined, order } });
    events = [];
    rows = [];
    list.setCount(0);
    await loadMore();
  }

  // After a change (merge, rename, drop, delete) reload what is loaded, in place:
  // the scroll position stays and the cards update.
  async function refreshLoaded() {
    const gen = ++generation;
    const want = Math.max(events.length, 1);
    const previous = pager;
    pager = null; // no "load more" on the old listing meanwhile
    const fresh = createPager(ctx.api, '/events', { query: { limit: PAGE, q: q || undefined, order } });
    const out = [];
    try {
      while (out.length < want && !fresh.done) out.push(...(await fresh.more()));
    } catch (e) {
      if (gen === generation) pager = previous; // keep scrolling the old listing
      throw e;
    }
    if (gen !== generation) return;
    pager = fresh;
    events = out;
    relayout();
    countEl.textContent = pager.done ? t('events.count.events', { count: events.length }) : t('events.count.eventsMore', { count: events.length });
    empty.hidden = events.length > 0;
  }

  let filterTimer = null;
  scope.listen(search, 'input', () => {
    clearTimeout(filterTimer);
    filterTimer = setTimeout(() => {
      const v = search.value.trim();
      ctx.navigate(v ? `/events?q=${encodeURIComponent(v)}` : '/events', { replace: true });
    }, 250);
  });
  scope.add(() => clearTimeout(filterTimer));
  scope.listen(mergeBtn, 'click', async () => {
    try {
      const ev = await mergeEvents(ctx.api, [...selected.values()]);
      if (!ev) return;
      selected.clear();
      updateSelectionUi(); // the list itself refreshes on events:changed
    } catch (e) {
      toastError(e);
    }
  });
  scope.listen(orderBtn, 'click', () => {
    order = order === 'desc' ? 'asc' : 'desc';
    saveOrder(order);
    showOrder();
    reset().catch(toastError);
  });
  scope.listen(clearBtn, 'click', () => {
    selected.clear();
    updateSelectionUi();
    for (const c of listHost.querySelectorAll('.event-card-check')) c.checked = false;
    for (const c of listHost.querySelectorAll('.event-card.selected')) c.classList.remove('selected');
  });

  const ro = new ResizeObserver(() => {
    const w = listHost.clientWidth;
    const min = phone() ? CARD_MIN_PHONE : CARD_MIN;
    const cols = Math.max(1, Math.floor((w + 12) / (min + 12)));
    if (cols !== columns) relayout();
  });
  ro.observe(listHost);
  scope.add(() => ro.disconnect());
  let changeTimer = null;
  scope.add(bus.on('events:changed', () => {
    clearTimeout(changeTimer);
    changeTimer = setTimeout(() => refreshLoaded().catch(toastError), 80);
  }));
  scope.add(() => clearTimeout(changeTimer));

  noEvent.hidden = !!q;
  await reset();
  updateSelectionUi();

  const el = h('section', { class: 'view view-events' },
    h('div', { class: 'view-header' }, title, countEl),
    h('div', { class: 'row events-toolbar' }, search, orderBtn, mergeBtn, clearBtn),
    noEvent,
    listHost, more, empty);

  return {
    el,
    update(next) {
      const nq = next.query.get('q') ?? '';
      if (Array.from(next.query.keys()).some((k) => k !== 'q')) return false;
      if (nq !== q) {
        q = nq;
        if (search.value.trim() !== q) search.value = q;
        noEvent.hidden = !!q;
        reset().catch(toastError);
      }
      return true;
    },
  };
}
