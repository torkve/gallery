// The viewer (lightbox): a full-screen overlay addressed by `?view=<id>` on the
// current route, so it is linkable and Back closes it. See js/media/README.txt.
//
// Preview first (thumbnail → 2048 px preview), the full-resolution rendition
// (`/download?variant=current`) once zoomed past the preview's resolution; wheel,
// pinch and double-click zoom, drag to pan; swipe/arrows to move through the
// listing with the neighbours' previews preloaded; video through `/stream` with a
// fallback to `/original`; Live Photo playback; RAW developer switcher; an info
// panel with editing of title/comment/rating/flag/date; extension points for
// toolbar actions, info-panel slots and image overlays (extensions.js).

import { apiUrl, ApiError, isAbort, request } from '../core/api.js';
import { scope as newScope } from '../core/component.js';
import { focus, h } from '../core/dom.js';
import { errorMessage } from '../core/errors.js';
import { formatBytes, formatDateTime, formatNumber } from '../core/format.js';
import { t } from '../core/i18n.js';
import { shortcut } from '../core/keys.js';
import { hasRole } from '../core/session.js';
import { menuButton } from '../core/ui/menu.js';
import { toast, toastError } from '../core/ui/toast.js';
import { confirmDialog } from '../core/ui/dialog.js';
import * as actions from './actions.js';
import { listViewerActions, listViewerOverlays, onExtensionsChanged, viewerSlot } from './extensions.js';
import { mediaIcon } from './icons.js';
import { originLabel } from './origin.js';
import { previewUrl, thumbUrl } from './thumbs.js';
import './strings.js';

/** The current location with `view=<id>` set (or removed for null). */
export function viewerUrl(id) {
  const u = new URL(location.href);
  if (id === null || id === undefined) u.searchParams.delete('view');
  else u.searchParams.set('view', String(id));
  return u.pathname + u.search + u.hash;
}

/** Alias for views that open the viewer themselves: ctx.navigate(openViewerUrl(id)). */
export const openViewerUrl = viewerUrl;

/**
 * Closes a viewer that was opened with a pushed history entry by going back, and
 * resolves once that traversal happened (its popstate, or a timeout). `history.back()`
 * is asynchronous: a viewer opened (pushState) before the traversal lands would be
 * undone by it, so openers wait for this promise first.
 */
export function goBack() {
  return new Promise((resolve) => {
    const done = () => {
      window.removeEventListener('popstate', done);
      clearTimeout(timer);
      // After the router's own popstate handling (same event, registered first).
      setTimeout(resolve, 0);
    };
    const timer = setTimeout(done, 1000);
    window.addEventListener('popstate', done);
    history.back();
  });
}

const SLIDESHOW_MS = 5000;
/** How long to wait for the server to prepare a Live Photo movie. */
const LIVE_PREPARE_MS = 120000;
const INFO_KEY = 'gallery.viewer.info';
const G = 'media.shortcuts.viewer';

function infoPreference() {
  try {
    const v = localStorage.getItem(INFO_KEY);
    if (v !== null) return v === '1';
  } catch {
    // ignore
  }
  return !window.matchMedia('(max-width: 760px)').matches;
}

function exposureLine(exif) {
  if (!exif) return '';
  const parts = [];
  if (exif.aperture) parts.push(`ƒ/${formatNumber(Math.round(exif.aperture * 10) / 10)}`);
  if (exif.shutter_s) parts.push(exif.shutter_s >= 1 ? `${formatNumber(exif.shutter_s)} s` : `1/${Math.round(1 / exif.shutter_s)} s`);
  if (exif.iso) parts.push(`ISO ${exif.iso}`);
  if (exif.focal_mm) parts.push(`${formatNumber(exif.focal_mm)} mm`);
  return parts.join(' · ');
}

function takenText(takenAt) {
  if (!takenAt?.local) return t('media.undated');
  const local = takenAt.local;
  const [d, time] = local.split('T');
  const [y, m, dd] = d.split('-').map(Number);
  const [hh, mm, ss] = (time ?? '0:0:0').split(':').map(Number);
  const text = formatDateTime(new Date(y, m - 1, dd, hh, mm, ss || 0), { dateStyle: 'full', timeStyle: 'medium' });
  if (takenAt.offset_min === null || takenAt.offset_min === undefined) return text;
  const o = takenAt.offset_min;
  const sign = o < 0 ? '−' : '+';
  const a = Math.abs(o);
  return `${text} (UTC${sign}${String(Math.floor(a / 60)).padStart(2, '0')}:${String(a % 60).padStart(2, '0')})`;
}

/**
 * @param {object} o
 * @param {object} o.api
 * @param {object} o.nav  { item(id) → summary|null, neighbor(id, dir) → Promise<id|null>,
 *                          ensure(id, detail) → Promise<void> } (the grid provides it)
 * @param {(p: Promise) => Promise} [o.apply]  grid result handler (patch tiles)
 * @param {string} [o.context]
 * @param {(id: number) => void} o.onNavigate   called to move (the grid replaces the URL)
 * @param {() => void} o.onClose
 *
 * Remove from library and Duplicate change which items a listing holds: they are
 * offered only with a grid (`o.apply`), which shows the result. Viewers hosted by
 * other views (createViewerHost: duplicates, upload, face clusters) leave them out.
 */
export function createViewerCore(o) {
  const life = newScope();
  const { api, nav } = o;
  const apply = o.apply ?? ((p) => p);
  const listActions = !!o.apply;
  let openScope = null; // while visible
  let itemScope = null; // per shown item
  let current = null; // { id, summary, detail }
  let showing = 0; // token
  let infoOpen = infoPreference();
  let slideshow = 0;
  let previous = null;

  // ---- DOM ----------------------------------------------------------------------

  const titleEl = h('div', { class: 'viewer-title' });
  const subEl = h('div', { class: 'viewer-sub muted small' });
  const toolbar = h('div', { class: 'viewer-tools', role: 'toolbar', 'aria-label': t('media.viewer.toolbar') });
  const closeBtn = iconBtn('close', t('media.viewer.close'), () => o.onClose());
  const bar = h('div', { class: 'viewer-bar' }, closeBtn, h('div', { class: 'viewer-heading' }, titleEl, subEl), toolbar);

  const preview = h('img', { class: 'viewer-img', alt: '', draggable: 'false' });
  const full = h('img', { class: 'viewer-img viewer-full', alt: '', draggable: 'false', hidden: true });
  const canvas = h('div', { class: 'viewer-canvas' }, preview, full);
  const overlays = h('div', { class: 'viewer-overlays' });
  const notice = h('div', { class: 'viewer-notice', hidden: true, role: 'status' });
  const liveBtn = h('button', { type: 'button', class: 'viewer-live', hidden: true, 'aria-label': t('media.viewer.live'), title: t('media.viewer.live') }, mediaIcon('live'), h('span', null, 'LIVE'));
  const liveStatus = h('div', { class: 'viewer-live-status', role: 'status', hidden: true, dataset: { testid: 'live-status' } });
  const stage = h('div', { class: 'viewer-stage', dataset: { testid: 'viewer-stage' } }, canvas, overlays, notice, liveBtn, liveStatus);
  const prevBtn = iconBtn('chevronLeft', t('media.viewer.prev'), () => go(-1), 'viewer-nav viewer-prev');
  const nextBtn = iconBtn('chevronRight', t('media.viewer.next'), () => go(1), 'viewer-nav viewer-next');
  const info = h('aside', { class: 'viewer-info', 'aria-label': t('media.viewer.info'), dataset: { testid: 'viewer-info' } });
  const main = h('div', { class: 'viewer-main' }, stage, prevBtn, nextBtn);
  const el = h('div', {
    class: 'viewer',
    role: 'dialog',
    'aria-modal': 'true',
    'aria-label': t('media.viewer.label'),
    tabindex: '-1',
    hidden: true,
    dataset: { testid: 'viewer' },
  }, bar, h('div', { class: 'viewer-body' }, main, info));

  function iconBtn(name, label, onClick, cls) {
    return h('button', { type: 'button', class: ['icon-button', cls], 'aria-label': label, title: label, on: { click: onClick } }, mediaIcon(name));
  }

  // ---- zoom / pan -----------------------------------------------------------------

  const z = { s: 1, fit: 1, tx: 0, ty: 0, iw: 1, ih: 1, W: 1, H: 1 };
  let fullWanted = false;

  function measureStage() {
    const r = stage.getBoundingClientRect();
    z.W = Math.max(1, r.width);
    z.H = Math.max(1, r.height);
  }

  function setImageSize(w, hgt) {
    z.iw = Math.max(1, w || 1);
    z.ih = Math.max(1, hgt || 1);
    canvas.style.setProperty('--iw', `${z.iw}px`);
    canvas.style.setProperty('--ih', `${z.ih}px`);
  }

  function fit() {
    measureStage();
    z.fit = Math.min(z.W / z.iw, z.H / z.ih, 4);
    z.s = z.fit;
    center();
    applyTransform();
  }

  function center() {
    const w = z.iw * z.s;
    const hh = z.ih * z.s;
    z.tx = w <= z.W ? (z.W - w) / 2 : Math.min(0, Math.max(z.W - w, z.tx));
    z.ty = hh <= z.H ? (z.H - hh) / 2 : Math.min(0, Math.max(z.H - hh, z.ty));
  }

  function applyTransform() {
    canvas.style.setProperty('--tx', `${z.tx}px`);
    canvas.style.setProperty('--ty', `${z.ty}px`);
    canvas.style.setProperty('--s', String(z.s));
    stage.classList.toggle('zoomed', z.s > z.fit * 1.01);
    const box = { x: z.tx, y: z.ty, w: z.iw * z.s, h: z.ih * z.s };
    for (const ov of activeOverlays) {
      try {
        ov.layout?.(box);
      } catch (e) {
        console.error('viewer overlay layout failed', e);
      }
    }
    // Past the preview's resolution: fetch the full-resolution rendition.
    const dpr = window.devicePixelRatio || 1;
    if (!fullWanted && current && current.summary?.kind !== 'video' && Math.max(z.iw, z.ih) * z.s * dpr > 2048 * 1.05) {
      fullWanted = true;
      loadFull();
    }
  }

  function zoomAt(px, py, factor) {
    const max = Math.max(z.fit * 1.001, 4);
    const s2 = Math.min(max, Math.max(z.fit, z.s * factor));
    if (s2 === z.s) return;
    z.tx = px - ((px - z.tx) * s2) / z.s;
    z.ty = py - ((py - z.ty) * s2) / z.s;
    z.s = s2;
    center();
    applyTransform();
  }

  function zoomBy(factor) {
    measureStage();
    zoomAt(z.W / 2, z.H / 2, factor);
  }

  function toggleZoom(px, py) {
    if (z.s > z.fit * 1.01) {
      z.s = z.fit;
      center();
      applyTransform();
    } else {
      zoomAt(px ?? z.W / 2, py ?? z.H / 2, Math.max(2, 1 / z.fit) );
    }
  }

  function loadFull() {
    if (!current) return;
    const id = current.id;
    const src = apiUrl(`/media/${id}/download`, { variant: 'current' });
    full.onload = () => {
      if (current?.id === id) {
        full.hidden = false;
        preview.classList.add('covered');
      }
    };
    full.onerror = () => {
      full.hidden = true;
    };
    full.src = src;
  }

  // Pointer handling: pan, pinch, swipe, double tap.
  const pointers = new Map();
  let gesture = null;
  let lastTap = 0;

  stage.addEventListener('wheel', (e) => {
    if (!current || current.summary?.kind === 'video') return;
    e.preventDefault();
    const r = stage.getBoundingClientRect();
    const unit = e.deltaMode === 1 ? 16 : e.deltaMode === 2 ? 400 : 1;
    zoomAt(e.clientX - r.left, e.clientY - r.top, Math.exp(-e.deltaY * unit * 0.0015));
  }, { passive: false });

  stage.addEventListener('pointerdown', (e) => {
    if (e.target instanceof Element && e.target.closest('button, video, a, input')) return;
    stage.setPointerCapture(e.pointerId);
    pointers.set(e.pointerId, { x: e.clientX, y: e.clientY });
    const r = stage.getBoundingClientRect();
    if (pointers.size === 1) {
      gesture = { kind: 'one', x0: e.clientX, y0: e.clientY, tx0: z.tx, ty0: z.ty, t0: performance.now(), moved: false };
    } else if (pointers.size === 2) {
      const [a, b] = Array.from(pointers.values());
      gesture = { kind: 'pinch', d0: Math.hypot(a.x - b.x, a.y - b.y), s0: z.s, cx: (a.x + b.x) / 2 - r.left, cy: (a.y + b.y) / 2 - r.top };
    }
  });
  stage.addEventListener('pointermove', (e) => {
    if (!pointers.has(e.pointerId) || !gesture) return;
    pointers.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (gesture.kind === 'pinch' && pointers.size >= 2) {
      const [a, b] = Array.from(pointers.values());
      const d = Math.hypot(a.x - b.x, a.y - b.y);
      if (gesture.d0 > 0) zoomAt(gesture.cx, gesture.cy, (gesture.s0 * d) / gesture.d0 / z.s);
      return;
    }
    if (gesture.kind !== 'one') return;
    const dx = e.clientX - gesture.x0;
    const dy = e.clientY - gesture.y0;
    if (Math.hypot(dx, dy) > 6) gesture.moved = true;
    if (z.s > z.fit * 1.01) {
      z.tx = gesture.tx0 + dx;
      z.ty = gesture.ty0 + dy;
      center();
      applyTransform();
    } else {
      canvas.style.setProperty('--swipe', `${dx}px`);
    }
  });
  const endPointer = (e) => {
    if (!pointers.has(e.pointerId)) return;
    pointers.delete(e.pointerId);
    const g = gesture;
    if (pointers.size > 0) {
      if (g?.kind === 'pinch') gesture = null;
      return;
    }
    gesture = null;
    canvas.style.setProperty('--swipe', '0px');
    if (!g || g.kind !== 'one' || e.type === 'pointercancel') return;
    const dx = e.clientX - g.x0;
    const dy = e.clientY - g.y0;
    const zoomed = z.s > z.fit * 1.01;
    if (!zoomed && Math.abs(dx) > 60 && Math.abs(dx) > Math.abs(dy) * 1.2) {
      go(dx < 0 ? 1 : -1);
      return;
    }
    if (!zoomed && dy > 120 && Math.abs(dy) > Math.abs(dx) * 1.5) {
      o.onClose();
      return;
    }
    if (!g.moved) {
      const now = performance.now();
      const r = stage.getBoundingClientRect();
      if (now - lastTap < 320) {
        lastTap = 0;
        toggleZoom(e.clientX - r.left, e.clientY - r.top);
      } else {
        lastTap = now;
      }
    }
  };
  stage.addEventListener('pointerup', endPointer);
  stage.addEventListener('pointercancel', endPointer);

  const ro = new ResizeObserver(() => {
    if (!current || el.hidden) return;
    const keepZoom = z.s > z.fit * 1.01;
    measureStage();
    z.fit = Math.min(z.W / z.iw, z.H / z.ih, 4);
    if (!keepZoom) z.s = z.fit;
    center();
    applyTransform();
  });
  ro.observe(stage);
  life.add(() => ro.disconnect());

  // ---- overlays (extension point) ----------------------------------------------------

  let activeOverlays = [];
  function mountOverlays(item, detail, s) {
    clearOverlays();
    if (item.kind === 'video') return;
    for (const def of listViewerOverlays()) {
      try {
        const inst = def.create({ item, detail, api, scope: s });
        if (inst?.el) {
          overlays.append(inst.el);
          activeOverlays.push(inst);
          s.add(() => inst.destroy?.());
        }
      } catch (e) {
        console.error(`viewer overlay ${def.id} failed`, e);
      }
    }
    applyTransform();
  }
  function clearOverlays() {
    overlays.replaceChildren();
    activeOverlays = [];
  }

  // ---- media display -------------------------------------------------------------------

  let video = null;
  let liveVideo = null;

  function clearMedia() {
    preview.removeAttribute('src');
    preview.classList.remove('covered', 'loaded');
    full.removeAttribute('src');
    full.hidden = true;
    full.onload = full.onerror = null;
    fullWanted = false;
    if (video) {
      video.pause();
      video.removeAttribute('src');
      video.load();
      video.remove();
      video = null;
    }
    if (liveVideo) {
      liveVideo.pause();
      liveVideo.removeAttribute('src');
      liveVideo.load();
      liveVideo.remove();
      liveVideo = null;
    }
    livePreparing = false;
    liveBtn.classList.remove('playing', 'busy');
    liveBtn.hidden = true;
    liveStatus.hidden = true;
    notice.hidden = true;
    canvas.hidden = false;
    stage.classList.remove('is-video');
  }

  function showNotice(text, withDownload) {
    notice.replaceChildren(h('p', null, text), withDownload && current ? h('a', { class: 'button', href: actions.downloadUrl(current.id), download: '', dataset: { native: '' } }, t('media.viewer.downloadOriginal')) : null);
    notice.hidden = false;
  }

  function showImage(item) {
    setImageSize(item.width, item.height);
    fit();
    // The thumbnail is usually cached: show it at once, then the preview.
    const placeholder = thumbUrl(item, 512);
    preview.src = placeholder;
    const p = new Image();
    p.decoding = 'async';
    p.onload = () => {
      if (current?.id !== item.id) return;
      preview.src = p.src;
      preview.classList.add('loaded');
      if (!item.width || !item.height) {
        setImageSize(p.naturalWidth, p.naturalHeight);
        fit();
      }
    };
    p.onerror = () => {
      if (current?.id !== item.id) return;
      showNotice(t('media.viewer.previewUnavailable'), true);
    };
    p.src = previewUrl(item);
    itemScope.add(() => {
      p.onload = p.onerror = null;
      p.src = '';
    });
  }

  function showVideo(item) {
    canvas.hidden = true;
    stage.classList.add('is-video');
    video = h('video', { class: 'viewer-video', controls: true, playsinline: true, preload: 'metadata', poster: thumbUrl(item, 512) });
    let fellBack = false;
    video.addEventListener('error', () => {
      if (!video || current?.id !== item.id) return;
      if (!fellBack) {
        fellBack = true;
        video.src = apiUrl(`/media/${item.id}/original`);
        video.load();
        return;
      }
      showNotice(t('media.viewer.videoUnavailable'), true);
    });
    video.src = apiUrl(`/media/${item.id}/stream`);
    stage.prepend(video);
    if (slideshow) video.play().catch(() => {});
  }

  function setupLive(item, detail) {
    const hasLive = item.live || detail?.files?.some((f) => f.role === 'live_movie');
    liveBtn.hidden = !hasLive || item.kind === 'video';
  }

  /** The Live Photo movie file of the current item (MediaDetail.files), or null. */
  function liveMovieFile() {
    return current?.detail?.files?.find((f) => f.role === 'live_movie' && f.id !== null && f.id !== undefined) ?? null;
  }

  function sleep(ms, signal) {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(resolve, ms);
      signal.addEventListener('abort', () => {
        clearTimeout(timer);
        reject(new DOMException('aborted', 'AbortError'));
      }, { once: true });
    });
  }

  /**
   * A playable URL of the current item's Live Photo movie. `/stream` answers
   * `503 derivative_unavailable` + `Retry-After` while the server prepares a
   * browser-playable copy: show the progress and ask again. Anything else falls
   * back to the movie file itself (`/files/{file_id}`).
   */
  async function liveSource(id, movie, signal) {
    const started = Date.now();
    for (;;) {
      try {
        const res = await request('GET', `/media/${id}/stream`, { headers: { Range: 'bytes=0-0', Accept: '*/*' }, raw: true, signal });
        res.body?.cancel().catch(() => {});
        return { url: apiUrl(`/media/${id}/stream`), kind: 'stream' };
      } catch (e) {
        if (isAbort(e)) throw e;
        const preparing = e instanceof ApiError && e.status === 503;
        if (!preparing || Date.now() - started > LIVE_PREPARE_MS) {
          if (movie) return { url: apiUrl(`/media/${id}/files/${movie.id}`), kind: 'file' };
          throw e;
        }
        const wait = Math.min(30, Math.max(1, e.retryAfter ?? 2));
        liveStatus.textContent = t('media.viewer.livePreparing', { seconds: Math.round((Date.now() - started) / 1000) });
        liveStatus.hidden = false;
        await sleep(wait * 1000, signal);
      }
    }
  }

  /** The movie cannot be played here: say so and offer the file instead. */
  function liveFailed(id, movie) {
    liveStatus.hidden = true;
    const href = movie ? apiUrl(`/media/${id}/files/${movie.id}`) : null;
    showNotice(t('media.viewer.liveCannotPlay'), false);
    if (href) {
      notice.append(h('a', { class: 'button', href, download: movie.file_name || '', dataset: { native: '', action: 'live-download' } }, t('media.viewer.liveDownload')));
    }
    notice.append(h('button', { type: 'button', class: 'button', dataset: { action: 'live-dismiss' }, on: { click: () => { notice.hidden = true; } } }, t('common.close')));
  }

  let livePreparing = false;
  async function playLive() {
    if (!current || liveVideo || livePreparing) return;
    const id = current.id;
    const scope = itemScope;
    const movie = liveMovieFile();
    livePreparing = true;
    liveBtn.classList.add('busy');
    let src;
    try {
      src = await liveSource(id, movie, scope.signal);
    } catch (e) {
      if (isAbort(e) || current?.id !== id) return;
      liveFailed(id, movie);
      return;
    } finally {
      if (current?.id === id) {
        livePreparing = false;
        liveBtn.classList.remove('busy');
        liveStatus.hidden = true;
      }
    }
    if (current?.id !== id || scope.disposed) return;
    const video = h('video', { class: 'viewer-live-video', muted: true, playsinline: true, autoplay: true });
    video.muted = true;
    liveVideo = video;
    const stop = () => {
      if (liveVideo !== video) return;
      video.remove();
      liveVideo = null;
      liveBtn.classList.remove('playing');
    };
    video.addEventListener('ended', stop);
    let fellBack = src.kind === 'file';
    video.addEventListener('error', () => {
      if (liveVideo !== video) return;
      // A stream the browser cannot decode: try the movie file itself, then give up.
      if (!fellBack && movie) {
        fellBack = true;
        video.src = apiUrl(`/media/${id}/files/${movie.id}`);
        video.load();
        video.play().catch(() => {});
        return;
      }
      stop();
      liveFailed(id, movie);
    });
    video.src = src.url;
    canvas.append(video);
    liveBtn.classList.add('playing');
    video.play().catch(() => {});
  }
  liveBtn.addEventListener('click', playLive);
  liveBtn.addEventListener('pointerenter', (e) => {
    if (e.pointerType === 'mouse') playLive();
  });

  // ---- preloading -------------------------------------------------------------------------

  const preloads = new Map(); // id → Image
  async function preloadAround(id) {
    const ids = [];
    for (const dir of [1, -1]) {
      try {
        const n = await nav.neighbor(id, dir);
        if (n !== null && n !== undefined) ids.push(n);
      } catch {
        // ignore
      }
    }
    if (current?.id !== id) return;
    for (const [k, img] of preloads) {
      if (!ids.includes(k)) {
        img.src = '';
        preloads.delete(k);
      }
    }
    for (const n of ids) {
      if (preloads.has(n)) continue;
      const it = nav.item(n);
      if (!it || it.kind === 'video') continue;
      const img = new Image();
      img.decoding = 'async';
      img.src = previewUrl(it);
      preloads.set(n, img);
    }
    prevBtn.disabled = !ids.length || !(await nav.neighbor(id, -1).catch(() => null));
    nextBtn.disabled = !(await nav.neighbor(id, 1).catch(() => null));
  }

  // ---- toolbar ------------------------------------------------------------------------------

  function buildToolbar() {
    const item = current?.summary;
    const editor = hasRole('editor');
    const nodes = [];
    if (item && editor && !item.trashed_at) {
      nodes.push(menuButton({ label: t('media.viewer.rate'), icon: 'more', items: () => actions.ratingMenuItems((r) => update({ rating: r }), { adjust: adjustRating }) }));
      nodes[nodes.length - 1].replaceChildren(mediaIcon('star', { filled: item.rating > 0 }));
      nodes[nodes.length - 1].dataset.action = 'rate';
      const flag = iconBtn('flag', item.flagged ? t('media.flag.off') : t('media.flag.on'), () => update({ flagged: !current.summary.flagged }), item.flagged ? 'is-on' : '');
      flag.setAttribute('aria-pressed', String(!!item.flagged));
      flag.dataset.action = 'flag';
      nodes.push(flag);
    }
    for (const def of listViewerActions()) {
      if (def.role && !hasRole(def.role)) continue;
      if (def.available && !safeAvailable(def)) continue;
      const b = iconBtn(def.icon ?? 'more', t(def.label), () => runViewerAction(def));
      b.dataset.action = def.id;
      nodes.push(b);
    }
    if (item?.kind !== 'video') {
      nodes.push(iconBtn('zoomOut', t('media.viewer.zoomOut'), () => zoomBy(1 / 1.5)));
      nodes.push(iconBtn('zoomIn', t('media.viewer.zoomIn'), () => zoomBy(1.5)));
    }
    const ss = iconBtn(slideshow ? 'pause' : 'slideshow', slideshow ? t('media.viewer.stopSlideshow') : t('media.viewer.slideshow'), toggleSlideshow);
    ss.dataset.action = 'slideshow';
    nodes.push(ss);
    nodes.push(iconBtn('fullscreen', t('media.viewer.fullscreen'), toggleFullscreen));
    if (item) {
      const dl = menuButton({
        label: t('common.download'),
        icon: 'download',
        items: [
          { label: t('media.download.original'), run: () => actions.downloadOne(item.id, 'original') },
          { label: t('media.download.current'), run: () => actions.downloadOne(item.id, 'current') },
        ],
      });
      nodes.push(dl);
    }
    if (item && editor) {
      if (item.trashed_at) {
        const r = iconBtn('restore', t('media.bulk.restore'), () => doRestore());
        r.dataset.action = 'restore';
        nodes.push(r);
        if (hasRole('admin')) {
          const p = iconBtn('trash', t('media.bulk.purge'), () => doPurge(), 'danger');
          p.dataset.action = 'purge';
          nodes.push(p);
        }
      } else {
        if (listActions) {
          const dup = iconBtn('copy', t('media.bulk.duplicate'), () => doDuplicate());
          dup.dataset.action = 'duplicate';
          nodes.push(dup);
          const rm = iconBtn('removeLib', t('media.bulk.remove'), () => doRemove(), 'danger');
          rm.dataset.action = 'remove';
          nodes.push(rm);
        }
        const tr = iconBtn('trash', t('media.bulk.trash'), () => doTrash(), 'danger');
        tr.dataset.action = 'trash';
        nodes.push(tr);
      }
    }
    const inf = iconBtn('info', t('media.viewer.info'), toggleInfo, infoOpen ? 'is-on' : '');
    inf.setAttribute('aria-pressed', String(infoOpen));
    inf.dataset.action = 'info';
    nodes.push(inf);
    toolbar.replaceChildren(...nodes);
  }

  function safeAvailable(def) {
    try {
      return def.available({ item: current?.summary, detail: current?.detail });
    } catch (e) {
      console.error(`viewer action ${def.id}: available() failed`, e);
      return false;
    }
  }

  function runViewerAction(def) {
    if (!current) return;
    Promise.resolve(def.run({ item: current.summary, detail: current.detail, api, viewer: handle, refresh: reloadDetail })).catch(toastError);
  }

  // ---- mutations ------------------------------------------------------------------------------

  /** PATCHes item `id` (default: the shown one) and refreshes what shows it. */
  async function update(body, id = current?.id) {
    if (id === undefined || id === null || !hasRole('editor')) return;
    try {
      const detail = await actions.patchMedia(api, id, body);
      if (current?.id === id) {
        const before = current.summary;
        current.detail = detail;
        current.summary = { ...current.summary, ...pickSummary(detail) };
        // Another developer / shown version: show the new rendition.
        if (renditionChanged(before, current.summary)) restartRendition(detail);
      }
      await apply(Promise.resolve({ changed: [id], patch: detail, reload: 'taken_at' in body }));
    } catch (e) {
      toastError(e);
    } finally {
      if (current?.id === id) renderAll();
    }
  }

  function renditionChanged(before, after) {
    return !!before && (before.edits_rev !== after.edits_rev || before.width !== after.width || before.height !== after.height);
  }

  /**
   * Shows the current item's new rendition in a fresh item scope: the old overlays
   * and a Live Photo movie still being prepared go with the old one.
   */
  function restartRendition(detail) {
    itemScope?.dispose();
    itemScope = openScope.child();
    clearMedia();
    clearOverlays();
    startMedia(current.summary);
    setupLive(current.summary, detail);
    mountOverlays(current.summary, detail, itemScope);
  }

  function pickSummary(d) {
    const out = {};
    for (const k of ['rating', 'flagged', 'hidden', 'title', 'trashed_at', 'taken_at', 'width', 'height', 'edits_rev', 'live', 'event_id']) {
      if (k in d) out[k] = d[k];
    }
    return out;
  }

  async function doTrash() {
    const id = current.id;
    try {
      await apply(actions.trash(api, [id]));
      toast(t('media.trash.done', { count: 1 }), {
        action: { label: t('common.undo'), run: () => apply(actions.restore(api, [id])).then(() => o.onRefresh?.()).catch(toastError) },
      });
      if (current?.id === id) {
        current.summary = { ...current.summary, trashed_at: new Date().toISOString() };
        buildToolbar();
      }
    } catch (e) {
      toastError(e);
    }
  }

  /**
   * Shotwell's `>` / `<`: one rating step from the shown item's rating. Steps are
   * queued so quick repeated presses each start from the previous step's result;
   * a step still queued when the viewer moves to another item is dropped.
   */
  let ratingSteps = Promise.resolve();
  function adjustRating(delta) {
    const id = current?.id;
    ratingSteps = ratingSteps.then(() => {
      // The viewer moved on meanwhile: the step was for the other item.
      if (!current?.summary || current.id !== id) return undefined;
      const before = current.summary.rating;
      const next = actions.adjustedRating(before, delta);
      return next !== before ? update({ rating: next }) : undefined;
    }).catch(toastError);
  }

  async function doDuplicate() {
    const id = current?.id;
    if (id === undefined || id === null || !listActions) return;
    try {
      await apply(actions.duplicate(api, [id]));
    } catch (e) {
      toastError(e);
    }
  }

  async function doRemove() {
    const id = current?.id;
    if (id === undefined || id === null || !listActions) return;
    try {
      // The grid's result handler drops the item and moves the viewer on.
      await apply(actions.confirmRemove(api, [id]));
    } catch (e) {
      toastError(e);
    }
  }

  async function doRestore() {
    const id = current.id;
    try {
      await apply(actions.restore(api, [id]));
      toast(t('media.restore.done', { count: 1 }));
      if (current?.id === id) {
        current.summary = { ...current.summary, trashed_at: null };
        buildToolbar();
      }
    } catch (e) {
      toastError(e);
    }
  }

  async function doPurge() {
    const id = current.id;
    const ok = await confirmDialog({ title: t('media.purge.title', { count: 1 }), message: t('media.purge.message'), confirm: t('media.purge.confirm'), danger: true });
    if (!ok) return;
    try {
      await apply(actions.purge(api, [id]));
      toast(t('media.purge.done', { count: 1 }));
    } catch (e) {
      toastError(e);
    }
  }

  async function editDate() {
    if (!current?.summary) return;
    const r = await actions.dateTimeDialog({ count: 1, takenAt: current.detail?.taken_at ?? current.summary.taken_at });
    if (!r) return;
    if (r.op === 'set_taken_at') {
      await update({ taken_at: r.args.taken_at });
    } else {
      const id = current?.id;
      if (id === undefined) return;
      try {
        await actions.bulkOp(api, [id], r.op, r.args);
        const detail = await api.get(`/media/${id}`);
        if (current?.id === id) {
          current.detail = detail;
          current.summary = { ...current.summary, ...pickSummary(detail) };
        }
        await apply(Promise.resolve({ changed: [id], patch: detail, reload: true }));
        if (current?.id === id) renderAll();
      } catch (e) {
        toastError(e);
      }
    }
  }

  // ---- info panel ---------------------------------------------------------------------------------

  function kv(label, value, attrs) {
    if (value === null || value === undefined || value === '') return null;
    return [h('dt', null, label), h('dd', attrs ?? null, value)];
  }

  function slot(name, c, fallback) {
    const fn = viewerSlot(name);
    if (!fn) return fallback();
    try {
      return fn(c);
    } catch (e) {
      console.error(`viewer slot ${name} failed`, e);
      return fallback();
    }
  }

  function renderInfo() {
    info.hidden = !infoOpen;
    el.classList.toggle('info-open', infoOpen);
    if (!infoOpen || !current) return;
    if (!current.summary) {
      info.replaceChildren(h('p', { class: 'muted' }, t('common.loading')));
      return;
    }
    const item = current.summary;
    const d = current.detail;
    info.dataset.id = String(current.id);
    info.dataset.detail = d ? '1' : '0';
    const editor = hasRole('editor');
    const s = itemScope;
    const c = { item, detail: d, api, scope: s, refresh: () => reloadDetail() };
    const parts = [];

    // Title and comment.
    if (editor) {
      const title = h('input', { type: 'text', class: 'viewer-title-input', value: item.title ?? '', placeholder: t('media.info.titlePlaceholder'), 'aria-label': t('media.info.title'), maxlength: '500', dataset: { field: 'title' } });
      // Edits belong to the item they were typed for, even if the viewer moved on.
      const forId = item.id;
      let savedTitle = item.title ?? '';
      const save = () => {
        const v = title.value.trim();
        if (savedTitle === v) return;
        savedTitle = v;
        update({ title: v || null }, forId);
      };
      title.addEventListener('change', save);
      title.addEventListener('keydown', (e) => {
        if (e.key === 'Enter') {
          e.preventDefault();
          title.blur();
        }
      });
      const comment = h('textarea', { class: 'viewer-comment', rows: '2', placeholder: t('media.info.commentPlaceholder'), 'aria-label': t('media.info.comment'), maxlength: '10000', dataset: { field: 'comment' } });
      comment.value = d?.comment ?? '';
      let savedComment = d?.comment ?? '';
      // Until the detail arrives the current comment is unknown: not editable yet.
      comment.disabled = !d;
      comment.addEventListener('change', () => {
        const v = comment.value.trim();
        if (savedComment === v) return;
        savedComment = v;
        update({ comment: v || null }, forId);
      });
      parts.push(h('div', { class: 'stack viewer-text' }, title, comment));
    } else {
      if (item.title) parts.push(h('h2', { class: 'viewer-info-title' }, item.title));
      if (d?.comment) parts.push(h('p', { class: 'viewer-info-comment' }, d.comment));
    }

    // Rating and flag.
    const stars = h('div', { class: 'viewer-stars', role: editor ? 'radiogroup' : undefined, 'aria-label': t('media.info.rating') });
    for (let r = 1; r <= 5; r++) {
      const on = item.rating >= r;
      if (editor) {
        stars.append(h('button', {
          type: 'button',
          class: ['star', on && 'on'],
          role: 'radio',
          'aria-checked': String(item.rating === r),
          'aria-label': t('media.rating.n', { count: r }),
          on: { click: () => update({ rating: item.rating === r ? 0 : r }) },
        }, on ? '★' : '☆'));
      } else {
        stars.append(h('span', { class: ['star', on && 'on'], 'aria-hidden': 'true' }, on ? '★' : '☆'));
      }
    }
    if (!editor) stars.setAttribute('aria-label', item.rating > 0 ? t('media.rating.n', { count: item.rating }) : t('media.rating.none'));
    const rejected = item.rating < 0 ? h('span', { class: 'badge badge-danger' }, t('media.rating.rejected')) : null;
    const flagged = editor
      ? h('label', { class: 'field-inline viewer-flag' },
        h('input', { type: 'checkbox', checked: !!item.flagged, dataset: { field: 'flagged' }, on: { change: (e) => update({ flagged: e.currentTarget.checked }) } }),
        h('span', null, t('media.flagged')))
      : item.flagged ? h('span', { class: 'badge' }, t('media.flagged')) : null;
    parts.push(h('div', { class: 'row viewer-rate' }, stars, rejected, flagged));

    // Facts.
    const dl = h('dl', { class: 'kv viewer-facts' });
    const when = h('span', null, takenText(d?.taken_at ?? item.taken_at));
    const dateRow = editor
      ? h('span', { class: 'row' }, when, h('button', { type: 'button', class: 'link-button', dataset: { action: 'edit-date' }, on: { click: editDate } }, t('media.info.editDate')))
      : when;
    dl.append(...(kv(t('media.info.taken'), dateRow) ?? []));
    if (d) {
      const camera = [d.exif?.camera_make, d.exif?.camera_model].filter(Boolean).join(' ');
      dl.append(...(kv(t('media.info.camera'), camera) ?? []));
      dl.append(...(kv(t('media.info.lens'), d.exif?.lens) ?? []));
      dl.append(...(kv(t('media.info.exposure'), exposureLine(d.exif)) ?? []));
      const dims = item.width && item.height ? `${item.width} × ${item.height}` : null;
      dl.append(...(kv(t('media.info.dimensions'), dims) ?? []));
      dl.append(...(kv(t('media.info.size'), d.size ? formatBytes(d.size) : null) ?? []));
      if (item.duration_ms) dl.append(...(kv(t('media.info.duration'), `${Math.round(item.duration_ms / 1000)} s`) ?? []));
      dl.append(...(kv(t('media.info.place'), d.place ? [d.place.name, d.place.country].filter(Boolean).join(', ') : null) ?? []));
      if (d.location) dl.append(...(kv(t('media.info.location'), `${d.location.lat.toFixed(5)}, ${d.location.lon.toFixed(5)}`, { class: 'mono' }) ?? []));
      dl.append(...(kv(t('media.info.imported'), d.imported_at ? formatDateTime(d.imported_at) : null) ?? []));
      if (d.origin) dl.append(...(kv(t('media.info.origin'), originLabel(d.origin.source, d.origin.device), { dataset: { testid: 'viewer-origin' } }) ?? []));
    }
    parts.push(dl);

    if (d) {
      // Event and tags (8c may replace these slots with editable versions).
      parts.push(slot('event', c, () => (d.event
        ? h('div', { class: 'viewer-section' }, h('h3', null, t('media.info.event')), h('div', { class: 'chips' }, h('a', { class: 'chip', href: `/events/${d.event.id}` }, d.event.name || t('media.info.unnamedEvent'))))
        : null)));
      parts.push(slot('tags', c, () => (d.tags?.length
        ? h('div', { class: 'viewer-section' }, h('h3', null, t('media.info.tags')), h('div', { class: 'chips' }, d.tags.map((tg) => h('span', { class: 'chip', title: tg.path }, tg.name))))
        : null)));
      parts.push(slot('people', c, () => {
        const names = [...new Set((d.faces ?? []).filter((f) => f.person_name).map((f) => f.person_name))];
        return names.length ? h('div', { class: 'viewer-section' }, h('h3', null, t('media.info.people')), h('div', { class: 'chips' }, names.map((n) => h('span', { class: 'chip' }, n)))) : null;
      }));
      parts.push(slot('map', c, () => null));
      parts.push(renderFiles(d, editor));
    } else {
      parts.push(h('p', { class: 'muted' }, t('common.loading')));
    }
    info.replaceChildren(...parts.filter(Boolean));
  }

  const ROLE_KEYS = { master: 'media.file.master', raw_development: 'media.file.rawDevelopment', edited: 'media.file.edited', live_movie: 'media.file.liveMovie', original: 'media.file.original', sidecar: 'media.file.sidecar' };

  function renderFiles(d, editor) {
    const files = d.files ?? [];
    const section = h('div', { class: 'viewer-section viewer-files' }, h('h3', null, t('media.info.files')));
    const list = h('ul', { class: 'list-plain stack' });
    // Version switcher: any of the master / edited versions / RAW developments can
    // be the shown file (PATCH current_file).
    const versions = editor ? actions.versionFiles(d) : [];
    const switchable = new Set(versions.length > 1 ? versions : []);
    for (const f of files) {
      list.append(h('li', { class: 'viewer-file' },
        h('div', { class: 'row' },
          h('strong', null, t(ROLE_KEYS[f.role] ?? 'media.file.other')),
          f.current ? h('span', { class: 'badge' }, t('media.file.current')) : null,
          f.developer ? h('span', { class: 'badge' }, t(`media.developer.${f.developer}`)) : null,
          switchable.has(f) && !f.current ? h('button', {
            type: 'button', class: 'small', dataset: { action: 'show-version', fileId: f.id === null ? 'master' : String(f.id) },
            on: { click: () => update({ current_file: f.id }) },
          }, t('media.file.show')) : null),
        h('div', { class: 'mono small viewer-path' }, f.rel_path || f.file_name),
        h('div', { class: 'muted small' }, [f.format?.toUpperCase(), f.width && f.height ? `${f.width} × ${f.height}` : null, formatBytes(f.size)].filter(Boolean).join(' · '))));
    }
    section.append(list);
    // RAW developer switcher (Shotwell's "Developer" menu).
    const master = files.find((f) => f.role === 'master');
    if (master?.format === 'raw' && editor) {
      const devs = new Set(['embedded']);
      for (const f of files) if (f.role === 'raw_development' && f.developer) devs.add(f.developer);
      if (d.developer) devs.add(d.developer);
      const select = h('select', { 'aria-label': t('media.info.developer'), dataset: { field: 'developer' } },
        [...devs].map((v) => h('option', { value: v, selected: v === d.developer }, t(`media.developer.${v}`))));
      select.addEventListener('change', () => update({ developer: select.value }));
      section.append(h('div', { class: 'field' }, h('label', null, t('media.info.developer')), select));
    }
    return section;
  }

  function renderHeading() {
    const item = current?.summary;
    titleEl.textContent = item ? item.title || current.detail?.file_name || t(item.kind === 'video' ? 'media.kind.video' : 'media.kind.photo') : '';
    subEl.textContent = item ? takenText(item.taken_at) : '';
  }

  /**
   * Re-renders heading, toolbar and info panel without losing the user's place:
   * a text field being edited is left alone, and focus returns to the equivalent
   * control (same data-action / data-field / star) after a re-render.
   */
  function renderAll() {
    const active = document.activeElement;
    // A field being typed into is kept — unless the panel shows another item.
    const editing = active instanceof Element && info.contains(active) && active.matches('input[type=text], textarea')
      && info.dataset.id === String(current?.id);
    const key = active instanceof Element && el.contains(active) ? focusKey(active) : null;
    renderHeading();
    buildToolbar();
    if (!editing) {
      renderInfo();
    } else if (info.dataset.detail === '0' && current?.detail) {
      // The panel was built before the detail arrived and the user is typing in
      // it: fill in (and unlock) the comment instead of rebuilding the panel.
      const comment = info.querySelector('[data-field=comment]');
      if (comment) {
        comment.value = current.detail.comment ?? '';
        comment.disabled = false;
      }
      info.dataset.detail = '1';
    }
    if (key && !editing && !el.contains(document.activeElement)) {
      const again = el.querySelector(key);
      if (again) focus(again);
    }
  }

  function focusKey(node) {
    if (node.dataset.action) return `[data-action="${CSS.escape(node.dataset.action)}"]`;
    if (node.dataset.field) return `[data-field="${CSS.escape(node.dataset.field)}"]`;
    if (node.classList.contains('star')) {
      const i = Array.from(info.querySelectorAll('.star')).indexOf(node);
      return i >= 0 ? `.viewer-stars .star:nth-child(${i + 1})` : null;
    }
    return null;
  }

  async function reloadDetail() {
    if (!current) return;
    const id = current.id;
    try {
      const d = await api.get(`/media/${id}`);
      if (current?.id !== id) return;
      const before = current.summary;
      current.detail = d;
      current.summary = { ...current.summary, ...pickSummary(d) };
      if (renditionChanged(before, current.summary)) {
        // Rotated / edited elsewhere: show the new rendition.
        restartRendition(d);
        renderAll();
        await apply(Promise.resolve({ changed: [id], patch: d }));
      }
      renderAll();
    } catch (e) {
      if (current?.id === id) toastError(e);
    }
  }

  // ---- show / navigation ------------------------------------------------------------------------

  async function show(id) {
    if (!openScope) open();
    if (current?.id === id) return;
    const token = ++showing;
    itemScope?.dispose();
    itemScope = openScope.child();
    clearMedia();
    clearOverlays();
    let summary = nav.item(id);
    current = { id, summary, detail: null };
    el.dataset.id = String(id);
    if (summary) startMedia(summary);
    renderAll();
    let detail = null;
    try {
      detail = await api.get(`/media/${id}`);
    } catch (e) {
      if (token !== showing) return;
      if (e instanceof ApiError && e.code === 'not_found') {
        showNotice(t('media.viewer.notFound'), false);
        canvas.hidden = true;
        return;
      }
      toastError(e);
      return;
    }
    if (token !== showing) return;
    current.detail = detail;
    if (!summary) {
      summary = pickSummaryFull(detail);
      current.summary = summary;
      startMedia(summary);
    } else {
      current.summary = { ...summary, ...pickSummary(detail) };
    }
    setupLive(current.summary, detail);
    mountOverlays(current.summary, detail, itemScope);
    renderAll();
    try {
      await nav.ensure?.(id, detail);
    } catch {
      // Navigation stays limited to this item.
    }
    if (token !== showing) return;
    preloadAround(id);
    if (slideshow) scheduleSlide();
  }

  function pickSummaryFull(d) {
    const keys = ['id', 'kind', 'format', 'taken_at', 'width', 'height', 'rating', 'flagged', 'hidden', 'trashed_at', 'offline', 'title', 'event_id', 'duration_ms', 'edits_rev', 'live'];
    const out = {};
    for (const k of keys) out[k] = d[k] ?? null;
    return out;
  }

  function startMedia(item) {
    if (item.kind === 'video') showVideo(item);
    else showImage(item);
    setupLive(item, null);
  }

  async function go(dir) {
    if (!current) return false;
    const next = await nav.neighbor(current.id, dir).catch(() => null);
    if (next === null || next === undefined) {
      if (slideshow) stopSlideshow();
      return false;
    }
    o.onNavigate(next);
    return true;
  }

  // ---- slideshow / fullscreen / info toggle ----------------------------------------------------

  let slideTimer = 0;
  function scheduleSlide() {
    clearTimeout(slideTimer);
    if (!slideshow) return;
    if (current?.summary?.kind === 'video' && video) {
      video.addEventListener('ended', () => slideshow && go(1), { once: true });
      return;
    }
    slideTimer = setTimeout(() => go(1), SLIDESHOW_MS);
  }
  function toggleSlideshow() {
    if (slideshow) stopSlideshow();
    else {
      slideshow = 1;
      el.classList.add('slideshow');
      scheduleSlide();
      buildToolbar();
    }
  }
  function stopSlideshow() {
    slideshow = 0;
    clearTimeout(slideTimer);
    el.classList.remove('slideshow');
    buildToolbar();
  }
  life.add(() => clearTimeout(slideTimer));

  function toggleFullscreen() {
    if (document.fullscreenElement) document.exitFullscreen?.().catch(() => {});
    // The whole document: menus and toasts live outside the viewer element.
    else document.documentElement.requestFullscreen?.().catch(() => {});
  }

  function toggleInfo() {
    infoOpen = !infoOpen;
    try {
      localStorage.setItem(INFO_KEY, infoOpen ? '1' : '0');
    } catch {
      // ignore
    }
    renderInfo();
    buildToolbar();
  }

  // ---- open / close ------------------------------------------------------------------------------

  function open() {
    openScope = life.child();
    previous = document.activeElement;
    document.body.append(el);
    el.hidden = false;
    document.documentElement.classList.add('viewer-open');
    const app = document.getElementById('app');
    if (app) {
      app.inert = true;
      openScope.add(() => {
        app.inert = false;
      });
    }
    openScope.add(() => document.documentElement.classList.remove('viewer-open'));
    openScope.add(onExtensionsChanged(() => {
      if (!current) return;
      renderAll();
      if (current.detail) mountOverlays(current.summary, current.detail, itemScope);
    }));
    registerShortcuts(openScope);
    focus(el);
  }

  function hide() {
    if (!openScope) return;
    showing += 1;
    stopSlideshow();
    if (document.fullscreenElement) document.exitFullscreen?.().catch(() => {});
    itemScope?.dispose();
    itemScope = null;
    clearMedia();
    clearOverlays();
    for (const img of preloads.values()) img.src = '';
    preloads.clear();
    current = null;
    openScope.dispose();
    openScope = null;
    el.hidden = true;
    el.remove();
    if (previous instanceof HTMLElement && previous.isConnected) focus(previous);
  }

  function registerShortcuts(s) {
    const reg = (combo, fn, description, extra) => s.add(shortcut(combo, fn, { description, group: G, ...extra }));
    reg('Escape', () => {
      if (slideshow) {
        stopSlideshow();
        return true;
      }
      if (document.fullscreenElement) return false;
      o.onClose();
      return true;
    }, 'media.shortcuts.viewerClose');
    reg('ArrowRight', () => {
      go(1);
      return true;
    }, 'media.shortcuts.viewerNext');
    reg('ArrowLeft', () => {
      go(-1);
      return true;
    }, 'media.shortcuts.viewerPrev');
    reg('PageDown', () => {
      go(1);
      return true;
    });
    reg('PageUp', () => {
      go(-1);
      return true;
    });
    reg('+', () => {
      zoomBy(1.25);
      return true;
    }, 'media.shortcuts.zoomIn');
    reg('-', () => {
      zoomBy(0.8);
      return true;
    }, 'media.shortcuts.zoomOut');
    reg('mod+=', () => {
      zoomBy(1.25);
      return true;
    }, undefined, { hidden: true });
    reg('mod++', () => {
      zoomBy(1.25);
      return true;
    }, undefined, { hidden: true });
    reg('mod+-', () => {
      zoomBy(0.8);
      return true;
    }, undefined, { hidden: true });
    reg('mod+0', () => {
      fit();
      return true;
    }, 'media.shortcuts.zoomFit');
    reg('F5', () => {
      toggleSlideshow();
      return true;
    }, 'media.shortcuts.slideshow');
    reg('F11', () => {
      toggleFullscreen();
      return true;
    }, 'media.shortcuts.fullscreen');
    reg('f', () => {
      toggleFullscreen();
      return true;
    });
    reg('i', () => {
      toggleInfo();
      return true;
    }, 'media.shortcuts.info');
    reg('mod+shift+x', () => {
      toggleInfo();
      return true;
    });
    reg(' ', () => {
      if (video) {
        if (video.paused) video.play().catch(() => {});
        else video.pause();
        return true;
      }
      if (liveBtn.hidden === false) {
        playLive();
        return true;
      }
      return go(1) && true;
    }, 'media.shortcuts.space');
    // Editing (Shotwell: 0–5 rating, 9 reject, Ctrl+G flag, Delete trash, F2 title).
    const editing = (fn) => () => {
      if (!current || !hasRole('editor') || current.summary?.trashed_at) return false;
      fn();
      return true;
    };
    for (let r = 0; r <= 5; r++) reg(String(r), editing(() => update({ rating: r })));
    reg('9', editing(() => update({ rating: -1 })));
    reg('mod+g', editing(() => update({ flagged: !current.summary.flagged })));
    reg('Delete', editing(() => doTrash()));
    if (listActions) {
      reg('shift+Delete', editing(() => doRemove()), 'media.shortcuts.remove');
      reg('mod+d', editing(() => doDuplicate()), 'media.shortcuts.duplicate');
    }
    reg('>', editing(() => adjustRating(1)), 'media.shortcuts.rateUp');
    reg('<', editing(() => adjustRating(-1)), 'media.shortcuts.rateDown');
    reg('mod+shift+d', editing(() => editDate()));
    reg('F2', () => {
      if (!infoOpen) toggleInfo();
      const input = info.querySelector('[data-field=title]');
      if (!input) return false;
      focus(input);
      input.select?.();
      return true;
    }, 'media.shortcuts.editTitle');
    reg('F3', () => {
      if (!infoOpen) toggleInfo();
      const input = info.querySelector('[data-field=comment]');
      if (!input) return false;
      focus(input);
      return true;
    }, 'media.shortcuts.editComment');
    for (const def of listViewerActions()) {
      if (!def.shortcut) continue;
      reg(def.shortcut, () => {
        if (!current || (def.role && !hasRole(def.role)) || (def.available && !safeAvailable(def))) return false;
        runViewerAction(def);
        return true;
      }, def.label);
    }
  }

  const handle = {
    el,
    show,
    hide,
    get isOpen() {
      return !!openScope;
    },
    get currentId() {
      return current?.id ?? null;
    },
    get current() {
      return current;
    },
    /** Items left the listing (trash, purge): move on or close. */
    async removed(ids) {
      if (!current || !ids.includes(current.id)) return;
      const id = current.id;
      const next = (await nav.neighbor(id, 1).catch(() => null)) ?? (await nav.neighbor(id, -1).catch(() => null));
      if (current?.id !== id) return;
      if (next !== null && next !== undefined) o.onNavigate(next);
      else o.onClose();
    },
    refresh: reloadDetail,
    zoomBy,
    toggleZoom,
    go,
    /** Zoom state (tests). */
    zoomState: () => ({ ...z }),
    destroy() {
      hide();
      life.dispose();
      el.remove();
    },
  };
  return handle;
}

/**
 * The viewer bound to a grid's source (used by grid.js).
 */
export function createViewer({ api, source, context, loadSegment, step, apply, onNavigate, onClose, onRefresh }) {
  const nav = {
    item: (id) => source.item(id),
    neighbor: async (id, dir) => (source.locate(id) ? step(id, dir) : null),
    async ensure(id, detail) {
      if (source.locate(id)) return;
      // A deep link: load the segment holding the item's capture day.
      const day = detail?.taken_at?.local?.slice(0, 10) ?? null;
      const s = source.segmentForDay(day);
      if (s) await loadSegment(s);
    },
  };
  return createViewerCore({ api, nav, apply, context, onNavigate, onClose, onRefresh });
}

/**
 * A viewer over a plain list of ids for views without a media grid (8c/8d):
 *
 *   const host = createViewerHost(ctx, { ids: () => currentIds });
 *   return { el, update: (c) => host.update(c) || false };
 *
 * `update(ctx)` opens/closes the viewer from `?view=` and returns true when only
 * `view` changed.
 */
export function createViewerHost(ctx, { ids, items }) {
  const s = ctx.scope.child();
  const list = () => (typeof ids === 'function' ? ids() : ids) ?? [];
  const byId = new Map((items ?? []).map((it) => [it.id, it]));
  let pushed = false;
  let backPending = null; // the history.back() of the last close, until it landed
  const core = createViewerCore({
    api: ctx.api,
    nav: {
      item: (id) => byId.get(id) ?? null,
      neighbor: async (id, dir) => {
        const l = list();
        const i = l.indexOf(id);
        return i < 0 ? null : l[i + dir] ?? null;
      },
    },
    onNavigate: (id) => ctx.navigate(viewerUrl(id), { replace: true }),
    onClose: () => {
      if (pushed) {
        pushed = false;
        const p = goBack().finally(() => {
          if (backPending === p) backPending = null;
        });
        backPending = p;
      } else ctx.navigate(viewerUrl(null), { replace: true });
    },
  });
  s.own(core);
  let initial = new URLSearchParams(ctx.query);
  const strip = (q) => {
    const p = new URLSearchParams(q);
    p.delete('view');
    p.sort();
    return p.toString();
  };
  const sync = (q) => {
    const raw = q.get('view');
    if (raw && /^\d+$/.test(raw)) core.show(Number(raw));
    else core.hide();
  };
  queueMicrotask(() => sync(initial));
  return {
    open(id) {
      if (backPending) {
        backPending.then(() => {
          if (!s.disposed) this.open(id);
        });
        return;
      }
      pushed = true;
      ctx.navigate(viewerUrl(id));
    },
    update(next) {
      if (strip(next.query) !== strip(initial)) return false;
      initial = new URLSearchParams(next.query);
      sync(next.query);
      return true;
    },
    viewer: core,
    destroy: () => s.dispose(),
  };
}
