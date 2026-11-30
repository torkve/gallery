// Virtual list — windowed rendering of large scrolling collections.
//
// INTERFACE (stable; other modules code against it):
//
//   const list = createVirtualList({
//     count: 10000,                         // number of items
//     estimateSize: (index) => 240,         // px height estimate of item `index`
//     render: (index) => Node,              // builds item `index` (called when it scrolls in)
//     release: (index, node) => {},         // optional: item scrolled out (revoke URLs, …)
//     overscan: 600,                        // px rendered above/below the viewport
//     scroller: 'window' | HTMLElement,     // what scrolls (default: the list element)
//     getKey: (index) => string,            // optional stable key (keeps nodes across setCount)
//   });
//   container.append(list.el);
//   list.setCount(n);                       // items appended/removed at the end
//   list.invalidate(fromIndex = 0);         // sizes from index on may have changed (resize, data)
//   list.scrollToIndex(i, { align: 'start' | 'center' });
//   list.visibleRange();                    // { start, end } (end exclusive)
//   list.destroy();
//
// Extra options / methods (8b):
//   measure: true           measure rendered items (ResizeObserver) and use the real
//                           height instead of the estimate (default true)
//   indexOfKey: (key) => i  fast key → index lookup for scroll anchoring (default:
//                           a search around the old index); -1 when gone
//   resolveAnchor: (key, delta, oldSize) => px | null   map the anchor item (top
//                           visible) to a list offset when it was replaced
//   stickyTop: () => px     height of a sticky header covering the top of the
//                           scroller (window scrolling under the top bar)
//   onRange: ({start, end}) called after the rendered range changed
//   role, class             attributes of the list element
//   list.offsetOf(i), list.sizeOf(i), list.totalSize(), list.indexAtOffset(px)
//   list.scrollToOffset(px) list offset px at the top of the viewport
//   list.viewport()         { top, bottom } of the visible part in list coordinates
//   list.refresh(i)         re-render item i if it is rendered
//   list.invalidate(from, { keep: (key) => bool, count })  keep still-valid rendered
//                           nodes; `count` changes the item count in the same step
//                           (items inserted/removed in the middle, anchoring intact)
//   list.update()           re-reads the scroll position now
//
// Only items intersecting the viewport ± overscan exist in the DOM; each is
// absolutely positioned with a CSS custom property (--vy), so moving items never
// touches layout of the others. Changes of sizes above the viewport keep the first
// visible item where it is (scroll anchoring by key), so content never jumps.

import { h } from './dom.js';

/**
 * @param {object} opts see the interface above
 */
export function createVirtualList(opts) {
  const { render, release } = opts;
  const estimate = opts.estimateSize ?? (() => 48);
  const overscan = opts.overscan ?? 600;
  const getKey = opts.getKey ?? null;
  const measure = opts.measure !== false;
  const stickyTop = opts.stickyTop ?? (() => 0);
  const winScroll = opts.scroller === 'window';
  const el = h('div', { class: ['vlist', winScroll || opts.scroller ? 'vlist-outer' : 'vlist-own', opts.class], role: opts.role ?? 'list' });
  const spacer = h('div', { class: 'vlist-spacer', 'aria-hidden': 'true' });
  el.append(spacer);
  const scroller = winScroll ? window : opts.scroller instanceof HTMLElement ? opts.scroller : el;

  let count = 0;
  let sizes = new Float64Array(0);
  let measured = new Uint8Array(0);
  let offsets = new Float64Array(1); // offsets[i] = top of item i; offsets[count] = total
  let dirtyFrom = Infinity; // offsets valid below this index
  const rendered = new Map(); // key → { index, node, top, size }
  let lastRange = { start: 0, end: 0 };
  let frame = 0;
  let destroyed = false;
  let anchor = null; // captured before a batch of changes: { key, delta }

  const keyOf = (i) => (getKey ? String(getKey(i)) : String(i));

  function grow(n) {
    if (n + 1 > offsets.length) {
      const cap = Math.max(n + 1, Math.ceil(offsets.length * 1.5));
      const o = new Float64Array(cap);
      o.set(offsets.subarray(0, Math.min(offsets.length, count + 1)));
      offsets = o;
    }
    if (n > sizes.length) {
      const cap = Math.max(n, Math.ceil(sizes.length * 1.5));
      const s = new Float64Array(cap);
      s.set(sizes.subarray(0, count));
      sizes = s;
      const m = new Uint8Array(cap);
      m.set(measured.subarray(0, count));
      measured = m;
    }
  }

  function setSizes(from, to) {
    for (let i = from; i < to; i++) {
      const v = Number(estimate(i));
      sizes[i] = Number.isFinite(v) && v >= 0 ? v : 0;
      measured[i] = 0;
    }
  }

  function settleOffsets() {
    if (dirtyFrom > count) return;
    let y = dirtyFrom === 0 ? 0 : offsets[dirtyFrom];
    for (let i = dirtyFrom; i < count; i++) {
      offsets[i] = y;
      y += sizes[i];
    }
    offsets[count] = y;
    dirtyFrom = Infinity;
    spacer.style.setProperty('height', `${y}px`);
  }

  function markDirty(i) {
    if (i < dirtyFrom) dirtyFrom = Math.max(0, i);
  }

  // ---- geometry of the viewport in list coordinates -------------------------

  let listTopCache = null;
  function listTop() {
    // Distance from the top of the scroll content to the list element.
    if (listTopCache !== null) return listTopCache;
    if (scroller === el) listTopCache = 0;
    else if (winScroll) listTopCache = el.getBoundingClientRect().top + window.scrollY;
    else listTopCache = el.getBoundingClientRect().top - scroller.getBoundingClientRect().top + scroller.scrollTop;
    return listTopCache;
  }
  function scrollPos() {
    return winScroll ? window.scrollY : scroller.scrollTop;
  }
  function viewportHeight() {
    return winScroll ? window.innerHeight : scroller.clientHeight;
  }
  function viewport() {
    const top = scrollPos() - listTop() + (winScroll ? stickyTop() : 0);
    return { top, bottom: scrollPos() - listTop() + viewportHeight() };
  }
  function scrollToListOffset(y) {
    const target = Math.max(0, y + listTop() - (winScroll ? stickyTop() : 0));
    if (winScroll) window.scrollTo(window.scrollX, target);
    else scroller.scrollTop = target;
  }

  /** Index of the item containing list offset y (clamped). */
  function indexAt(y) {
    settleOffsets();
    if (count === 0) return 0;
    let lo = 0;
    let hi = count - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (offsets[mid] <= y) lo = mid;
      else hi = mid - 1;
    }
    return lo;
  }

  // ---- anchoring --------------------------------------------------------------

  function captureAnchor() {
    if (anchor || !rendered.size) return;
    const vp = viewport();
    let best = null;
    for (const [key, r] of rendered) {
      if (r.top + r.size <= vp.top) continue;
      if (!best || r.top < best.top) best = { key, top: r.top, index: r.index };
    }
    if (best) {
      const r = rendered.get(best.key);
      anchor = { key: best.key, delta: vp.top - best.top, index: best.index, size: r?.size ?? 0 };
    }
  }

  function findKey(key, near) {
    if (opts.indexOfKey) return opts.indexOfKey(key);
    if (!getKey) {
      const i = Number(key);
      return i < count ? i : -1;
    }
    const lim = Math.min(count, 4000);
    for (let d = 0; d < lim; d++) {
      const a = near + d;
      const b = near - d;
      if (a < count && keyOf(a) === key) return a;
      if (d && b >= 0 && b < count && keyOf(b) === key) return b;
    }
    return -1;
  }

  function applyAnchor() {
    const a = anchor;
    anchor = null;
    if (!a) return;
    if (opts.resolveAnchor) {
      // The caller may map an anchor whose item was replaced (a placeholder that
      // became real content) to a list offset itself.
      settleOffsets();
      const y = opts.resolveAnchor(a.key, a.delta, a.size);
      if (typeof y === 'number' && Number.isFinite(y)) {
        if (Math.abs(y - viewport().top) >= 1) scrollToListOffset(y);
        return;
      }
    }
    const i = findKey(a.key, a.index);
    if (i < 0) return;
    settleOffsets();
    const delta = Math.min(a.delta, Math.max(0, sizes[i] - 1));
    const want = offsets[i] + delta;
    const vp = viewport();
    if (Math.abs(want - vp.top) >= 1) scrollToListOffset(want);
  }

  // ---- rendering ----------------------------------------------------------------

  const ro = measure && 'ResizeObserver' in window
    ? new ResizeObserver((entries) => {
      let changed = false;
      for (const e of entries) {
        const node = e.target;
        const key = node.dataset.vkey;
        const r = rendered.get(key);
        if (!r || r.node !== node) continue;
        const hgt = e.borderBoxSize?.[0]?.blockSize ?? node.offsetHeight;
        if (!(hgt > 0) || Math.abs(hgt - sizes[r.index]) < 0.5) continue;
        if (!changed) captureAnchor();
        changed = true;
        sizes[r.index] = hgt;
        measured[r.index] = 1;
        // offsets[r.index] is still right; everything after it moves.
        markDirty(r.index);
      }
      if (changed) {
        settleOffsets();
        positionAll();
        applyAnchor();
        schedule();
      }
    })
    : null;

  function place(r) {
    r.top = offsets[r.index];
    r.size = sizes[r.index];
    r.node.style.setProperty('--vy', `${r.top}px`);
  }

  function positionAll() {
    for (const r of rendered.values()) {
      if (r.index < count) place(r);
    }
  }

  function drop(key, r) {
    rendered.delete(key);
    ro?.unobserve(r.node);
    r.node.remove();
    try {
      release?.(r.index, r.node);
    } catch (e) {
      console.error('virtual list release failed', e);
    }
  }

  function sync() {
    frame = 0;
    if (destroyed) return;
    settleOffsets();
    listTopCache = null;
    const vp = viewport();
    let start = 0;
    let end = 0;
    if (count > 0) {
      start = indexAt(Math.max(0, vp.top - overscan));
      end = Math.min(count, indexAt(vp.bottom + overscan) + 1);
    }
    // Re-resolve moved keys; drop items outside the range or whose key is gone.
    for (const [key, r] of Array.from(rendered)) {
      if (r.index >= count || keyOf(r.index) !== key) {
        const i = findKey(key, Math.min(r.index, Math.max(0, count - 1)));
        if (i < 0 || keyOf(i) !== key) {
          drop(key, r);
          continue;
        }
        r.index = i;
      }
      if (r.index < start || r.index >= end) drop(key, r);
    }
    const fresh = [];
    for (let i = start; i < end; i++) {
      const key = keyOf(i);
      let r = rendered.get(key);
      if (r) {
        if (r.index !== i || r.top !== offsets[i]) {
          r.index = i;
          place(r);
        }
        continue;
      }
      const node = render(i);
      if (!(node instanceof Element)) continue;
      node.classList.add('vlist-item');
      node.dataset.vkey = key;
      r = { index: i, node, top: 0, size: 0 };
      place(r);
      rendered.set(key, r);
      fresh.push(node);
    }
    if (fresh.length) {
      el.append(...fresh);
      if (ro) for (const n of fresh) ro.observe(n);
    }
    if (start !== lastRange.start || end !== lastRange.end) {
      lastRange = { start, end };
      opts.onRange?.(lastRange);
    }
  }

  function schedule() {
    if (!frame && !destroyed) frame = requestAnimationFrame(sync);
  }

  const onScroll = () => schedule();
  const onResize = () => {
    listTopCache = null;
    schedule();
  };
  scroller.addEventListener('scroll', onScroll, { passive: true });
  window.addEventListener('resize', onResize);

  function setCount(n) {
    n = Math.max(0, Math.floor(n));
    captureAnchor();
    const old = count;
    grow(n);
    count = n;
    if (n > old) setSizes(old, n);
    markDirty(Math.min(old, n));
    settleOffsets();
    applyAnchor();
    schedule();
  }

  // Initial state.
  setCount(opts.count ?? 0);

  return {
    el,
    setCount,
    invalidate(from = 0, { keep, count: newCount } = {}) {
      captureAnchor();
      if (newCount !== undefined) {
        // Items were inserted/removed in the middle: resize first, re-measure from `from`.
        newCount = Math.max(0, Math.floor(newCount));
        grow(newCount);
        count = newCount;
      }
      from = Math.max(0, Math.min(from, count));
      setSizes(from, count);
      markDirty(from);
      settleOffsets();
      // Re-render what is shown from `from` on (its content may have changed),
      // except nodes the caller knows are still valid (`keep(key)`; their index is
      // re-resolved by key in sync()).
      for (const [key, r] of Array.from(rendered)) {
        if (r.index >= from && !keep?.(key)) drop(key, r);
      }
      applyAnchor();
      sync();
    },
    refresh(i) {
      for (const [key, r] of Array.from(rendered)) {
        if (r.index === i) drop(key, r);
      }
      schedule();
    },
    scrollToIndex(i, { align = 'start' } = {}) {
      if (count === 0) return;
      settleOffsets();
      i = Math.max(0, Math.min(count - 1, i));
      let y = offsets[i];
      if (align === 'center') {
        const visible = viewportHeight() - (winScroll ? stickyTop() : 0);
        y -= Math.max(0, (visible - sizes[i]) / 2);
      } else if (align === 'nearest') {
        const vp = viewport();
        if (offsets[i] >= vp.top && offsets[i] + sizes[i] <= vp.bottom) return;
        if (offsets[i] + sizes[i] > vp.bottom) y = offsets[i] + sizes[i] - (vp.bottom - vp.top);
      }
      listTopCache = null;
      scrollToListOffset(y);
      sync();
    },
    scrollToOffset(y) {
      listTopCache = null;
      scrollToListOffset(y);
      sync();
    },
    visibleRange() {
      settleOffsets();
      if (count === 0) return { start: 0, end: 0 };
      const vp = viewport();
      return { start: indexAt(Math.max(0, vp.top)), end: Math.min(count, indexAt(vp.bottom) + 1) };
    },
    viewport() {
      listTopCache = null;
      return viewport();
    },
    offsetOf(i) {
      settleOffsets();
      return offsets[Math.max(0, Math.min(count, i))];
    },
    sizeOf(i) {
      return sizes[i] ?? 0;
    },
    totalSize() {
      settleOffsets();
      return offsets[count];
    },
    indexAtOffset: indexAt,
    get count() {
      return count;
    },
    /** The rendered node of item i, or null. */
    nodeAt(i) {
      for (const r of rendered.values()) if (r.index === i) return r.node;
      return null;
    },
    update() {
      listTopCache = null;
      sync();
    },
    destroy() {
      if (destroyed) return;
      destroyed = true;
      if (frame) cancelAnimationFrame(frame);
      scroller.removeEventListener('scroll', onScroll);
      window.removeEventListener('resize', onResize);
      ro?.disconnect();
      for (const [key, r] of Array.from(rendered)) drop(key, r);
      el.remove();
    },
  };
}
