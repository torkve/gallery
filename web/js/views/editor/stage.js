// The editor stage: draws an edit document from the source canvas with exact
// geometry (geometry.js) and a client-side colour preview (colour.js), and hosts the
// active tool's SVG overlay and the server's authoritative render.
//
//   const stage = createStage(scope);
//   stage.setSource(source);                 // from source.js
//   stage.show({ doc, mode, adjustments });  // mode: 'result' | 'full' (crop/straighten)
//   stage.view                               // { scale, ox, oy, dims, toTarget(), fromTarget() }

import { h, svg } from '../../core/dom.js';
import { applyAdjustments, applyRedEye, compileAdjustments, histogram, isIdentityAdjustments } from './colour.js';
import { apply, chain, invert, pipeline, scale as scaleM } from './geometry.js';

const PAD = 20;

export function createStage(scope) {
  const canvas = h('canvas', { class: 'editor-canvas', 'aria-hidden': 'true' });
  const server = h('img', { class: 'editor-server', alt: '', hidden: true, draggable: 'false' });
  const overlay = svg('svg', { class: 'editor-overlay', 'aria-hidden': 'true' });
  const el = h('div', { class: 'editor-stage', dataset: { render: 'client' } }, canvas, server, overlay);
  const ctx = canvas.getContext('2d', { willReadFrequently: true });

  let source = null;
  let geomSource = null;
  let geomKey = '';
  let state = { doc: null, mode: 'result', adjustments: null };
  let frame = 0;
  let layoutFn = null;
  let histogramFn = null;
  let serverInfo = null; // { img loaded for doc key, ok }
  let lastView = null;

  const ro = new ResizeObserver(() => schedule());
  ro.observe(el);
  scope.add(() => ro.disconnect());
  scope.add(() => cancelAnimationFrame(frame));

  function schedule() {
    if (frame) return;
    frame = requestAnimationFrame(() => {
      frame = 0;
      render();
    });
  }

  function redeyeSource() {
    const circles = state.doc?.redeye ?? [];
    const key = JSON.stringify(circles);
    if (key === geomKey && geomSource) return geomSource;
    geomKey = key;
    if (!circles.length) {
      geomSource = source.canvas;
      return geomSource;
    }
    const c = document.createElement('canvas');
    c.width = source.canvas.width;
    c.height = source.canvas.height;
    const cx = c.getContext('2d', { willReadFrequently: true });
    cx.drawImage(source.canvas, 0, 0);
    const data = cx.getImageData(0, 0, c.width, c.height);
    applyRedEye(data, circles.map((r) => ({ x: (r.x + 0.5) * source.k - 0.5, y: (r.y + 0.5) * source.ky - 0.5, radius: Math.max(1, r.radius * source.k) })));
    cx.putImageData(data, 0, 0);
    geomSource = c;
    return c;
  }

  function render() {
    const cssW = el.clientWidth;
    const cssH = el.clientHeight;
    if (!cssW || !cssH || !source || !state.doc) return;
    const dpr = window.devicePixelRatio || 1;
    const bw = Math.round(cssW * dpr);
    const bh = Math.round(cssH * dpr);
    if (canvas.width !== bw || canvas.height !== bh) {
      canvas.width = bw;
      canvas.height = bh;
    }
    overlay.setAttribute('viewBox', `0 0 ${cssW} ${cssH}`);
    overlay.setAttribute('width', String(cssW));
    overlay.setAttribute('height', String(cssH));

    const p = pipeline(state.doc);
    const full = state.mode === 'full';
    const T = full ? p.rawToFull : p.rawToDisplay;
    const unit = scaleM(1 / source.k, 1 / source.ky);
    const dims = full ? p.full : p.display;
    const pad = full ? PAD + 8 : PAD;
    const s = Math.max(1e-6, Math.min((cssW - 2 * pad) / dims[0], (cssH - 2 * pad) / dims[1]));
    const ox = (cssW - dims[0] * s) / 2;
    const oy = (cssH - dims[1] * s) / 2;
    const V = [s, 0, 0, s, ox, oy];
    const Vinv = invert(V);

    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.clearRect(0, 0, bw, bh);
    const rx = Math.round(ox * dpr);
    const ry = Math.round(oy * dpr);
    const rw = Math.max(1, Math.round(dims[0] * s * dpr));
    const rh = Math.max(1, Math.round(dims[1] * s * dpr));
    ctx.save();
    ctx.beginPath();
    ctx.rect(rx, ry, rw, rh);
    ctx.clip();
    ctx.fillStyle = '#000';
    ctx.fillRect(rx, ry, rw, rh);
    const M = chain(scaleM(dpr), V, T, unit);
    ctx.setTransform(M[0], M[1], M[2], M[3], M[4], M[5]);
    ctx.imageSmoothingEnabled = true;
    ctx.imageSmoothingQuality = 'high';
    ctx.drawImage(redeyeSource(), 0, 0);
    ctx.restore();

    const adj = state.adjustments ?? state.doc.adjustments;
    const wantColour = !isIdentityAdjustments(adj);
    if (wantColour || histogramFn) {
      const x = Math.max(0, rx);
      const y = Math.max(0, ry);
      const w = Math.min(bw - x, rw);
      const hh = Math.min(bh - y, rh);
      if (w > 0 && hh > 0) {
        const data = ctx.getImageData(x, y, w, hh);
        if (histogramFn) histogramFn(histogram(data));
        if (wantColour) {
          applyAdjustments(data, compileAdjustments(adj));
          ctx.putImageData(data, x, y);
        }
      }
    }

    lastView = {
      scale: s,
      ox,
      oy,
      dims,
      pipeline: p,
      mode: state.mode,
      rect: { x: ox, y: oy, w: dims[0] * s, h: dims[1] * s },
      size: [cssW, cssH],
      /** Client (viewport) coordinates → target (display or oriented full canvas) coordinates. */
      toTarget(clientX, clientY) {
        const r = el.getBoundingClientRect();
        return apply(Vinv, clientX - r.left, clientY - r.top);
      },
      /** Target coordinates → stage CSS pixels. */
      fromTarget(x, y) {
        return apply(V, x, y);
      },
    };
    placeServer();
    layoutFn?.(lastView);
  }

  function placeServer() {
    const v = lastView;
    const show = !!(v && serverInfo?.ok && serverInfo.key === docKey(state.doc) && state.mode === 'result' && !state.adjustments);
    server.hidden = !show;
    el.dataset.render = show ? 'server' : 'client';
    if (show) {
      server.style.setProperty('--x', `${v.ox}px`);
      server.style.setProperty('--y', `${v.oy}px`);
      server.style.setProperty('--w', `${v.dims[0] * v.scale}px`);
      server.style.setProperty('--h', `${v.dims[1] * v.scale}px`);
    }
  }

  function docKey(doc) {
    return doc ? JSON.stringify(doc) : '';
  }

  return {
    el,
    overlay,
    get view() {
      return lastView;
    },
    setSource(src) {
      source = src;
      geomSource = null;
      geomKey = '';
      schedule();
    },
    /** state: { doc, mode: 'result'|'full', adjustments?: trial adjustments } */
    show(next) {
      state = { mode: 'result', adjustments: null, ...next };
      schedule();
    },
    /** The active tool's layout callback (called after every render with the view). */
    setLayout(fn) {
      layoutFn = fn;
      if (lastView) fn?.(lastView);
    },
    /** Receives the histogram of the pre-colour pixels after every render (or null to stop). */
    setHistogram(fn) {
      histogramFn = fn;
      schedule();
    },
    /**
     * Loads the server's render of `doc` (saved as revision `rev`) from `url`.
     * Resolves to 'shown' | 'mismatch' | 'error'.
     */
    async loadServer(url, doc) {
      const key = docKey(doc);
      serverInfo = { key, ok: false };
      placeServer();
      const img = new Image();
      img.decoding = 'async';
      const outcome = await new Promise((resolve) => {
        img.addEventListener('load', () => resolve('load'), { once: true });
        img.addEventListener('error', () => resolve('error'), { once: true });
        img.src = url;
      });
      if (serverInfo?.key !== key) return 'stale';
      if (outcome === 'error') {
        serverInfo = { key, ok: false, result: 'error' };
        placeServer();
        return 'error';
      }
      const p = pipeline(doc);
      const want = p.display[0] / p.display[1];
      const got = img.naturalWidth && img.naturalHeight ? img.naturalWidth / img.naturalHeight : want;
      const ok = Math.abs(got - want) / want < 0.02;
      if (ok) server.src = url;
      serverInfo = { key, ok, result: ok ? 'shown' : 'mismatch' };
      placeServer();
      return serverInfo.result;
    },
    clearServer() {
      serverInfo = null;
      placeServer();
    },
    redraw: schedule,
  };
}
