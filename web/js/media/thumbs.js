// Thumbnails: URLs, size choice by device pixel ratio, and a lazy loader that only
// requests images near the viewport and cancels requests of images that scrolled
// away before they finished (fast scrolling through a large library must not queue
// thousands of downloads). See js/media/README.txt.

import { apiUrl } from '../core/api.js';

export const THUMB_SIZES = [256, 512];

/** URL of a thumbnail (with the edit revision as cache buster). */
export function thumbUrl(item, size) {
  const id = typeof item === 'object' ? item.id : item;
  const rev = typeof item === 'object' ? item.edits_rev : undefined;
  return apiUrl(`/media/${id}/thumb/${size}`, rev !== undefined && rev !== null ? { v: rev } : undefined);
}

/** URL of the 2048 px preview. */
export function previewUrl(item) {
  return apiUrl(`/media/${item.id}/preview`, item.edits_rev !== undefined && item.edits_rev !== null ? { v: item.edits_rev } : undefined);
}

/** 256 or 512 for a tile whose long edge is `cssPx` CSS pixels on this screen. */
export function thumbSize(cssPx) {
  const dpr = window.devicePixelRatio || 1;
  return cssPx * dpr <= 256 * 1.15 ? 256 : 512;
}

const MAX_IN_FLIGHT = 12;

/**
 * Creates a lazy loader.
 * @param {{ rootMargin?: string, root?: Element|null }} [opts]
 * @returns {{ observe(img: HTMLImageElement, item: object, cssPx: number): void,
 *             unobserve(img: HTMLImageElement): void, destroy(): void, stats(): object }}
 */
export function createThumbLoader(opts = {}) {
  const entries = new Map(); // img → { item, size, state: 'idle'|'queued'|'loading'|'done'|'error' }
  const queue = [];
  let inFlight = 0;
  let started = 0;
  let cancelled = 0;
  let destroyed = false;

  const io = new IntersectionObserver((records) => {
    for (const r of records) {
      const e = entries.get(r.target);
      if (!e) continue;
      e.near = r.isIntersecting;
      if (r.isIntersecting) {
        if (e.state === 'idle') enqueue(r.target, e);
      } else if (e.state === 'queued') {
        e.state = 'idle';
      } else if (e.state === 'loading') {
        cancel(r.target, e);
      }
    }
    pump();
  }, { root: opts.root ?? null, rootMargin: opts.rootMargin ?? '300px 0px' });

  function enqueue(img, e) {
    e.state = 'queued';
    queue.push(img);
  }

  function cancel(img, e) {
    // Dropping src aborts the request in every engine.
    img.removeAttribute('src');
    e.state = 'idle';
    inFlight -= 1;
    cancelled += 1;
  }

  function finish(img, ok) {
    const e = entries.get(img);
    if (!e || e.state !== 'loading') return;
    e.state = ok ? 'done' : 'error';
    inFlight -= 1;
    const tile = img.closest('.media-tile');
    if (ok) {
      img.classList.add('loaded');
      tile?.classList.remove('thumb-error');
    } else {
      img.removeAttribute('src');
      tile?.classList.add('thumb-error');
    }
    pump();
  }

  function pump() {
    while (inFlight < MAX_IN_FLIGHT && queue.length && !destroyed) {
      const img = queue.shift();
      const e = entries.get(img);
      if (!e || e.state !== 'queued') continue;
      e.state = 'loading';
      inFlight += 1;
      started += 1;
      img.src = thumbUrl(e.item, e.size);
    }
  }

  const onLoad = (ev) => finish(ev.currentTarget, true);
  const onError = (ev) => finish(ev.currentTarget, false);

  return {
    observe(img, item, cssPx) {
      if (destroyed) return;
      const prev = entries.get(img);
      if (prev) this.unobserve(img);
      img.decoding = 'async';
      img.addEventListener('load', onLoad);
      img.addEventListener('error', onError);
      entries.set(img, { item, size: thumbSize(cssPx), state: 'idle', near: false });
      io.observe(img);
    },
    unobserve(img) {
      const e = entries.get(img);
      if (!e) return;
      io.unobserve(img);
      img.removeEventListener('load', onLoad);
      img.removeEventListener('error', onError);
      if (e.state === 'loading') {
        img.removeAttribute('src');
        inFlight -= 1;
        cancelled += 1;
      }
      entries.delete(img);
      pump();
    },
    /** Counters for tests: { started, cancelled, inFlight, observed }. */
    stats() {
      return { started, cancelled, inFlight, observed: entries.size };
    },
    destroy() {
      destroyed = true;
      io.disconnect();
      for (const [img, e] of entries) {
        img.removeEventListener('load', onLoad);
        img.removeEventListener('error', onError);
        if (e.state === 'loading') img.removeAttribute('src');
      }
      entries.clear();
      queue.length = 0;
    },
  };
}
