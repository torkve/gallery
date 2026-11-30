// Geometry tools of the editor: crop, straighten, red-eye. Each tool works on a
// trial copy of the document, draws its own SVG overlay on the stage and is applied
// (one undo step) or cancelled.
//
//   const tool = createCropTool({ doc, stage, scope, onChange });
//   tool.panel        Node for the side panel
//   tool.trial()      document to render while the tool is open
//   tool.mode         'full' (uncropped canvas) or 'result'
//   tool.dirty        true when apply() would change the document
//   tool.apply()      → new document (or null when nothing changed)
//   tool.destroy()

import { h, svg, uid } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { formatNumber } from '../../core/format.js';
import {
  apply as applyM, cropSize, cropToRect, decompose, fullCrop, inscribedCrop, levelAngle,
  mapRect, orientedSize, pipeline, rectToCrop,
} from './geometry.js';
import { sameDoc, update } from './model.js';
import { icon } from './icons.js';

const HANDLE = 10;

// ---------------------------------------------------------------------------- crop

/** Aspect presets (width / height of the landscape form; null = free). */
export const ASPECTS = [
  { id: 'free', label: 'editor.crop.free', ratio: null },
  { id: 'original', label: 'editor.crop.original', ratio: 'original' },
  { id: 'square', label: 'editor.crop.square', ratio: 1 },
  { id: '4:3', text: '4:3', ratio: 4 / 3 },
  { id: '3:2', text: '3:2', ratio: 3 / 2 },
  { id: '16:9', text: '16:9', ratio: 16 / 9 },
  { id: '16:10', text: '16:10', ratio: 16 / 10 },
  { id: '5:4', text: '5:4', ratio: 5 / 4 },
  { id: '7:5', text: '7:5', ratio: 7 / 5 },
];

/** Rectangle from a fixed anchor to a moving point, with an optional ratio, inside bounds. */
export function rectFromAnchor(ax, ay, px, py, ratio, bounds, min) {
  const right = px >= ax;
  const down = py >= ay;
  const maxW = right ? bounds.w - ax : ax;
  const maxH = down ? bounds.h - ay : ay;
  let w = Math.min(Math.abs(px - ax), maxW);
  let hh = Math.min(Math.abs(py - ay), maxH);
  if (ratio) {
    if (w / Math.max(hh, 1e-9) > ratio) w = hh * ratio;
    else hh = w / ratio;
    if (w > maxW) {
      w = maxW;
      hh = w / ratio;
    }
    if (hh > maxH) {
      hh = maxH;
      w = hh * ratio;
    }
  }
  w = Math.max(w, Math.min(min, maxW));
  hh = Math.max(hh, Math.min(min, maxH));
  return { x: right ? ax : ax - w, y: down ? ay : ay - hh, w, h: hh };
}

/** Resizes `r` by dragging `handle` (n/s/e/w/ne/nw/se/sw) to (px, py). */
export function resizeRect(r, handle, px, py, ratio, bounds, min) {
  const x1 = r.x + r.w;
  const y1 = r.y + r.h;
  if (handle.length === 2) {
    const ax = handle.includes('w') ? x1 : r.x;
    const ay = handle.includes('n') ? y1 : r.y;
    return rectFromAnchor(ax, ay, px, py, ratio, bounds, min);
  }
  const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
  let { x, y, w, h: hh } = r;
  if (handle === 'e' || handle === 'w') {
    if (handle === 'e') w = clamp(px, x + min, bounds.w) - x;
    else {
      const nx = clamp(px, 0, x1 - min);
      w = x1 - nx;
      x = nx;
    }
    if (ratio) {
      const cy = r.y + r.h / 2;
      hh = w / ratio;
      const maxH = 2 * Math.min(cy, bounds.h - cy);
      if (hh > maxH) {
        hh = maxH;
        const nw = hh * ratio;
        if (handle === 'w') x = x1 - nw;
        w = nw;
      }
      y = cy - hh / 2;
    }
  } else {
    if (handle === 's') hh = clamp(py, y + min, bounds.h) - y;
    else {
      const ny = clamp(py, 0, y1 - min);
      hh = y1 - ny;
      y = ny;
    }
    if (ratio) {
      const cx = r.x + r.w / 2;
      w = hh * ratio;
      const maxW = 2 * Math.min(cx, bounds.w - cx);
      if (w > maxW) {
        w = maxW;
        const nh = w / ratio;
        if (handle === 'n') y = y1 - nh;
        hh = nh;
      }
      x = cx - w / 2;
    }
  }
  return { x, y, w, h: hh };
}

/** The largest rectangle of `ratio` around the centre of `r` that fits in bounds, about r's area. */
export function fitRatio(r, ratio, bounds) {
  if (!ratio) return r;
  const area = r.w * r.h;
  let w = Math.sqrt(area * ratio);
  let hh = w / ratio;
  const k = Math.min(1, bounds.w / w, bounds.h / hh);
  w *= k;
  hh *= k;
  let x = r.x + r.w / 2 - w / 2;
  let y = r.y + r.h / 2 - hh / 2;
  x = Math.min(bounds.w - w, Math.max(0, x));
  y = Math.min(bounds.h - hh, Math.max(0, y));
  return { x, y, w, h: hh };
}

function makeRange({ label, min, max, step, value, format, onInput, onChange, name, resetValue = 0 }) {
  const id = uid(`rng-${name}`);
  const out = h('output', { for: id, class: 'editor-range-value' }, format(value));
  const input = h('input', {
    id, name, type: 'range', min: String(min), max: String(max), step: String(step), value: String(value),
    on: {
      input: () => {
        out.textContent = format(Number(input.value));
        onInput?.(Number(input.value));
      },
      change: () => onChange?.(Number(input.value)),
      dblclick: () => {
        input.value = String(resetValue);
        out.textContent = format(resetValue);
        onInput?.(resetValue);
        onChange?.(resetValue);
      },
    },
  });
  return {
    el: h('div', { class: 'editor-range' }, h('div', { class: 'row-between' }, h('label', { for: id }, label), out), input),
    input,
    set(v) {
      input.value = String(v);
      out.textContent = format(v);
    },
  };
}

export { makeRange };

/** Shared overlay helpers: a dim mask with a hole, and the image outline. */
function maskPath(outer, inner) {
  const r = (q) => `M${q.x} ${q.y}h${q.w}v${q.h}h${-q.w}z`;
  return inner ? r(outer) + r(inner) : r(outer);
}

export function createCropTool({ doc, stage, scope, onChange }) {
  const p0 = pipeline(doc);
  const [fw, fh] = p0.full;
  const bounds = { w: fw, h: fh };
  // Current crop in oriented full-canvas coordinates.
  const initial = mapRect(p0.canvasToFull, cropToRect(p0.crop));
  let rect = { ...initial };
  let aspect = 'free';
  let portrait = fh > fw;
  const min = Math.max(2, Math.min(fw, fh) / 200);

  const g = svg('g', { class: 'editor-crop' });
  const mask = svg('path', { class: 'editor-mask', 'fill-rule': 'evenodd' });
  const frame = svg('rect', { class: 'editor-crop-frame' });
  const thirds = [0, 1, 2, 3].map(() => svg('line', { class: 'editor-thirds' }));
  const handles = ['nw', 'n', 'ne', 'e', 'se', 's', 'sw', 'w'].map((id) => svg('rect', { class: 'editor-handle', dataset: { handle: id }, width: HANDLE, height: HANDLE }));
  g.append(mask, ...thirds, frame, ...handles);
  stage.overlay.replaceChildren(g);
  stage.overlay.classList.add('editor-overlay-active');
  stage.overlay.dataset.tool = 'crop';

  const sizeOut = h('output', { class: 'muted small', dataset: { testid: 'crop-size' } });

  function ratioValue() {
    const a = ASPECTS.find((x) => x.id === aspect);
    if (!a || !a.ratio) return null;
    let r = a.ratio === 'original' ? Math.max(fw, fh) / Math.min(fw, fh) : a.ratio;
    if (portrait) r = 1 / r;
    return r;
  }

  function canvasCrop() {
    const c = mapRect(p0.fullToCanvas, rect);
    return rectToCrop(c, p0.canvas[0], p0.canvas[1]);
  }

  function trialDoc() {
    const crop = canvasCrop();
    const full = fullCrop(p0.canvas[0], p0.canvas[1]);
    const isFull = !doc.straighten && crop.left === full.left && crop.top === full.top && crop.right === full.right && crop.bottom === full.bottom;
    return update(doc, { crop: isFull ? null : crop });
  }

  function layout(view) {
    if (!view || view.mode !== 'full') return;
    const a = view.fromTarget(rect.x, rect.y);
    const b = view.fromTarget(rect.x + rect.w, rect.y + rect.h);
    const r = { x: Math.min(a[0], b[0]), y: Math.min(a[1], b[1]), w: Math.abs(b[0] - a[0]), h: Math.abs(b[1] - a[1]) };
    mask.setAttribute('d', maskPath(view.rect, r));
    for (const [k, v] of Object.entries(r)) frame.setAttribute(k === 'w' ? 'width' : k === 'h' ? 'height' : k, String(v));
    thirds.forEach((ln, i) => {
      const vertical = i < 2;
      const f = (i % 2) + 1;
      if (vertical) {
        const x = r.x + (r.w * f) / 3;
        ln.setAttribute('x1', x); ln.setAttribute('x2', x); ln.setAttribute('y1', r.y); ln.setAttribute('y2', r.y + r.h);
      } else {
        const y = r.y + (r.h * f) / 3;
        ln.setAttribute('y1', y); ln.setAttribute('y2', y); ln.setAttribute('x1', r.x); ln.setAttribute('x2', r.x + r.w);
      }
    });
    const pos = { nw: [0, 0], n: [0.5, 0], ne: [1, 0], e: [1, 0.5], se: [1, 1], s: [0.5, 1], sw: [0, 1], w: [0, 0.5] };
    for (const hd of handles) {
      const [fx, fy] = pos[hd.dataset.handle];
      hd.setAttribute('x', String(r.x + r.w * fx - HANDLE / 2));
      hd.setAttribute('y', String(r.y + r.h * fy - HANDLE / 2));
    }
    const c = canvasCrop();
    const [cw, ch] = cropSize(c);
    const [dw, dh] = orientedSize(doc.orientation, cw, ch);
    sizeOut.textContent = t('editor.crop.size', { w: formatNumber(dw), h: formatNumber(dh) });
  }

  let drag = null;
  function hitHandle(clientX, clientY) {
    const r = stage.el.getBoundingClientRect();
    const x = clientX - r.left;
    const y = clientY - r.top;
    for (const hd of handles) {
      const hx = Number(hd.getAttribute('x')) + HANDLE / 2;
      const hy = Number(hd.getAttribute('y')) + HANDLE / 2;
      if (Math.abs(hx - x) <= HANDLE && Math.abs(hy - y) <= HANDLE) return hd.dataset.handle;
    }
    return null;
  }

  const clampPt = ([x, y]) => [Math.min(fw, Math.max(0, x)), Math.min(fh, Math.max(0, y))];

  scope.listen(stage.overlay, 'pointerdown', (e) => {
    if (e.button !== 0) return;
    const view = stage.view;
    if (!view) return;
    e.preventDefault();
    stage.overlay.setPointerCapture(e.pointerId);
    const pt = clampPt(view.toTarget(e.clientX, e.clientY));
    const handle = hitHandle(e.clientX, e.clientY);
    const inside = pt[0] > rect.x && pt[0] < rect.x + rect.w && pt[1] > rect.y && pt[1] < rect.y + rect.h;
    if (handle) drag = { kind: 'resize', handle, start: { ...rect } };
    else if (inside) drag = { kind: 'move', from: pt, start: { ...rect } };
    else drag = { kind: 'new', from: pt };
  });
  scope.listen(stage.overlay, 'pointermove', (e) => {
    const view = stage.view;
    if (!drag || !view) {
      const hd = view && hitHandle(e.clientX, e.clientY);
      stage.overlay.dataset.cursor = hd ?? '';
      return;
    }
    const pt = clampPt(view.toTarget(e.clientX, e.clientY));
    const ratio = ratioValue();
    if (drag.kind === 'move') {
      const dx = pt[0] - drag.from[0];
      const dy = pt[1] - drag.from[1];
      rect = {
        ...drag.start,
        x: Math.min(fw - drag.start.w, Math.max(0, drag.start.x + dx)),
        y: Math.min(fh - drag.start.h, Math.max(0, drag.start.y + dy)),
      };
    } else if (drag.kind === 'resize') {
      rect = resizeRect(drag.start, drag.handle, pt[0], pt[1], ratio, bounds, min);
    } else {
      rect = rectFromAnchor(drag.from[0], drag.from[1], pt[0], pt[1], ratio, bounds, min);
    }
    stage.redraw();
    onChange?.();
  });
  const end = () => {
    drag = null;
  };
  scope.listen(stage.overlay, 'pointerup', end);
  scope.listen(stage.overlay, 'pointercancel', end);

  // ---- panel
  const select = h('select', {
    name: 'aspect',
    on: {
      change: () => {
        aspect = select.value;
        rect = fitRatio(rect, ratioValue(), bounds);
        stage.redraw();
        onChange?.();
      },
    },
  }, ASPECTS.map((a) => h('option', { value: a.id }, a.text ?? t(a.label))));
  const selId = uid('aspect');
  select.id = selId;
  const swap = h('button', {
    type: 'button', class: 'icon-button', 'aria-label': t('editor.crop.swap'), title: t('editor.crop.swap'), dataset: { action: 'crop-swap' },
    on: {
      click: () => {
        portrait = !portrait;
        rect = fitRatio(rect, ratioValue(), bounds);
        stage.redraw();
        onChange?.();
      },
    },
  }, icon('swap'));
  const panel = h('div', { class: 'stack editor-tool-panel', dataset: { tool: 'crop' } },
    h('div', { class: 'field' }, h('label', { for: selId }, t('editor.crop.aspect')), h('div', { class: 'row' }, select, swap)),
    sizeOut,
    h('p', { class: 'muted small' }, t('editor.crop.hint')));

  stage.setLayout(layout);
  return {
    id: 'crop',
    label: 'editor.crop',
    mode: 'full',
    panel,
    trial: () => update(doc, {}),
    get dirty() {
      return !sameDoc(trialDoc(), doc);
    },
    apply() {
      const next = trialDoc();
      return sameDoc(next, doc) ? null : next;
    },
    /** Keyboard: arrows move the rectangle by 1 % of the image; with resize, grow/shrink it. */
    nudge(dx, dy, resize) {
      const sx = (fw / 100) * dx;
      const sy = (fh / 100) * dy;
      if (resize) {
        rect = resizeRect(rect, dx ? 'e' : 's', rect.x + rect.w + sx, rect.y + rect.h + sy, ratioValue(), bounds, min);
      } else {
        rect = { ...rect, x: Math.min(fw - rect.w, Math.max(0, rect.x + sx)), y: Math.min(fh - rect.h, Math.max(0, rect.y + sy)) };
      }
      stage.redraw();
      onChange?.();
      return true;
    },
    /** For tests: the current rectangle in oriented full-canvas coordinates. */
    get rect() {
      return { ...rect };
    },
    set rect(r) {
      rect = { ...r };
      stage.redraw();
    },
    destroy() {
      stage.setLayout(null);
      stage.overlay.replaceChildren();
      stage.overlay.classList.remove('editor-overlay-active');
      delete stage.overlay.dataset.tool;
    },
  };
}

// ---------------------------------------------------------------------------- straighten

export function createStraightenTool({ doc, stage, scope, onChange }) {
  const sign = decompose(doc.orientation).mirrored ? -1 : 1;
  const [W, H] = [doc.basis.width, doc.basis.height];
  let raw = doc.straighten || 0;
  let line = null; // { x0, y0, x1, y1 } in stage CSS px

  const g = svg('g', { class: 'editor-straighten' });
  const mask = svg('path', { class: 'editor-mask', 'fill-rule': 'evenodd' });
  const frame = svg('rect', { class: 'editor-crop-frame' });
  const grid = svg('g', { class: 'editor-grid' });
  const guide = svg('line', { class: 'editor-guide' });
  guide.setAttribute('visibility', 'hidden');
  g.append(grid, mask, frame, guide);
  stage.overlay.replaceChildren(g);
  stage.overlay.classList.add('editor-overlay-active');
  stage.overlay.dataset.tool = 'straighten';

  const round2 = (v) => Math.round(v * 100) / 100;
  const clampA = (v) => Math.min(45, Math.max(-45, v));

  function trialDoc() {
    if (raw === (doc.straighten || 0)) return update(doc, {});
    const crop = inscribedCrop(W, H, doc.crop, doc.straighten || 0, raw);
    let next = update(doc, { straighten: raw, crop });
    if (!raw) {
      const [cw, ch] = cropSize(crop);
      if (cw === W && ch === H) next = update(next, { crop: null });
    }
    return next;
  }

  let trialCache = null;
  let trialKey = null;
  function trial() {
    if (trialKey !== raw) {
      trialKey = raw;
      trialCache = trialDoc();
    }
    return trialCache;
  }

  function layout(view) {
    if (!view || view.mode !== 'full') return;
    const p = view.pipeline;
    const r0 = mapRect(p.canvasToFull, cropToRect(p.crop));
    const a = view.fromTarget(r0.x, r0.y);
    const b = view.fromTarget(r0.x + r0.w, r0.y + r0.h);
    const r = { x: Math.min(a[0], b[0]), y: Math.min(a[1], b[1]), w: Math.abs(b[0] - a[0]), h: Math.abs(b[1] - a[1]) };
    mask.setAttribute('d', maskPath(view.rect, r));
    frame.setAttribute('x', r.x); frame.setAttribute('y', r.y); frame.setAttribute('width', r.w); frame.setAttribute('height', r.h);
    const lines = [];
    const n = 8;
    for (let i = 1; i < n; i++) {
      const x = view.rect.x + (view.rect.w * i) / n;
      const y = view.rect.y + (view.rect.h * i) / n;
      lines.push(svg('line', { x1: x, x2: x, y1: view.rect.y, y2: view.rect.y + view.rect.h }));
      lines.push(svg('line', { y1: y, y2: y, x1: view.rect.x, x2: view.rect.x + view.rect.w }));
    }
    grid.replaceChildren(...lines);
    if (line) {
      guide.setAttribute('x1', line.x0); guide.setAttribute('y1', line.y0);
      guide.setAttribute('x2', line.x1); guide.setAttribute('y2', line.y1);
      guide.setAttribute('visibility', 'visible');
    } else {
      guide.setAttribute('visibility', 'hidden');
    }
  }

  const slider = makeRange({
    label: t('editor.straighten.angle'), name: 'angle', min: -45, max: 45, step: 0.1, value: sign * raw,
    format: (v) => t('editor.straighten.degrees', { value: formatNumber(Math.round(v * 10) / 10) }),
    onInput: (v) => setRaw(sign * v),
  });

  function setRaw(v) {
    raw = round2(clampA(v));
    slider.set(sign * raw);
    onChange();
  }

  const local = (e) => {
    const r = stage.el.getBoundingClientRect();
    return [e.clientX - r.left, e.clientY - r.top];
  };
  scope.listen(stage.overlay, 'pointerdown', (e) => {
    if (e.button !== 0) return;
    e.preventDefault();
    stage.overlay.setPointerCapture(e.pointerId);
    const [x, y] = local(e);
    line = { x0: x, y0: y, x1: x, y1: y };
    stage.redraw();
  });
  scope.listen(stage.overlay, 'pointermove', (e) => {
    if (!line) return;
    const [x, y] = local(e);
    line.x1 = x;
    line.y1 = y;
    stage.redraw();
  });
  scope.listen(stage.overlay, 'pointerup', () => {
    if (!line) return;
    const a = levelAngle(line.x0, line.y0, line.x1, line.y1, raw, doc.orientation);
    line = null;
    if (a !== null) setRaw(a);
    else stage.redraw();
  });
  scope.listen(stage.overlay, 'pointercancel', () => {
    line = null;
    stage.redraw();
  });

  const reset = h('button', { type: 'button', dataset: { action: 'straighten-reset' }, on: { click: () => setRaw(0) } }, t('editor.reset'));
  const panel = h('div', { class: 'stack editor-tool-panel', dataset: { tool: 'straighten' } },
    slider.el, h('div', { class: 'row' }, reset),
    h('p', { class: 'muted small' }, t('editor.straighten.hint')));

  stage.setLayout(layout);
  return {
    id: 'straighten',
    label: 'editor.straighten',
    mode: 'full',
    panel,
    trial,
    get dirty() {
      return raw !== (doc.straighten || 0);
    },
    apply() {
      const next = trial();
      return sameDoc(next, doc) ? null : next;
    },
    /** For tests: set the raw angle. */
    setAngle: setRaw,
    destroy() {
      stage.setLayout(null);
      stage.overlay.replaceChildren();
      stage.overlay.classList.remove('editor-overlay-active');
      delete stage.overlay.dataset.tool;
    },
  };
}

// ---------------------------------------------------------------------------- red-eye

export function createRedEyeTool({ doc, stage, scope, onChange }) {
  let circles = doc.redeye.map((c) => ({ ...c }));
  let selected = -1;
  let screenRadius = 14;
  const [W, H] = [doc.basis.width, doc.basis.height];

  const g = svg('g', { class: 'editor-redeye' });
  stage.overlay.replaceChildren(g);
  stage.overlay.classList.add('editor-overlay-active');
  stage.overlay.dataset.tool = 'redeye';

  const count = h('output', { class: 'muted small', dataset: { testid: 'redeye-count' } });

  function trial() {
    return update(doc, { redeye: circles });
  }

  // raw → display is a rotation (+ mirror) and a translation: lengths are preserved.
  function layout(view) {
    if (!view || view.mode !== 'result') return;
    const p = view.pipeline;
    const nodes = circles.map((c, i) => {
      const [dx, dy] = applyM(p.rawToDisplay, c.x + 0.5, c.y + 0.5);
      const [sx, sy] = view.fromTarget(dx, dy);
      return svg('circle', { cx: sx, cy: sy, r: Math.max(2, c.radius * view.scale), class: ['editor-redeye-circle', i === selected && 'selected'], dataset: { index: i } });
    });
    g.replaceChildren(...nodes);
    count.textContent = t('editor.redeye.count', { count: circles.length });
    removeBtn.disabled = selected < 0;
    clearBtn.disabled = !circles.length;
  }

  function changed() {
    onChange();
  }

  function pick(e) {
    const view = stage.view;
    if (!view) return -1;
    const r = stage.el.getBoundingClientRect();
    const x = e.clientX - r.left;
    const y = e.clientY - r.top;
    let best = -1;
    let bestD = Infinity;
    circles.forEach((c, i) => {
      const [dx, dy] = applyM(view.pipeline.rawToDisplay, c.x + 0.5, c.y + 0.5);
      const [sx, sy] = view.fromTarget(dx, dy);
      const d = Math.hypot(sx - x, sy - y);
      if (d <= Math.max(6, c.radius * view.scale) && d < bestD) {
        best = i;
        bestD = d;
      }
    });
    return best;
  }

  function toRaw(e) {
    const view = stage.view;
    const [dx, dy] = view.toTarget(e.clientX, e.clientY);
    const [dw, dh] = view.pipeline.display;
    if (dx < 0 || dy < 0 || dx > dw || dy > dh) return null;
    const [rx, ry] = applyM(view.pipeline.displayToRaw, dx, dy);
    const x = Math.floor(rx);
    const y = Math.floor(ry);
    if (x < 0 || y < 0 || x >= W || y >= H) return null;
    return { x, y };
  }

  let drag = null;
  scope.listen(stage.overlay, 'pointerdown', (e) => {
    if (e.button !== 0 || !stage.view) return;
    e.preventDefault();
    const hit = pick(e);
    if (hit >= 0) {
      selected = hit;
      drag = { index: hit };
      stage.overlay.setPointerCapture(e.pointerId);
      stage.redraw();
      return;
    }
    const pt = toRaw(e);
    if (!pt) return;
    const radius = Math.max(1, Math.round(screenRadius / stage.view.scale));
    circles = [...circles, { x: pt.x, y: pt.y, radius }];
    selected = circles.length - 1;
    changed();
  });
  scope.listen(stage.overlay, 'pointermove', (e) => {
    if (!drag) return;
    const pt = toRaw(e);
    if (!pt) return;
    circles = circles.map((c, i) => (i === drag.index ? { ...c, x: pt.x, y: pt.y } : c));
    changed();
  });
  const end = () => {
    drag = null;
  };
  scope.listen(stage.overlay, 'pointerup', end);
  scope.listen(stage.overlay, 'pointercancel', end);

  const removeSelected = () => {
    if (selected < 0) return false;
    circles = circles.filter((_, i) => i !== selected);
    selected = -1;
    changed();
    return true;
  };

  const slider = makeRange({
    label: t('editor.redeye.radius'), name: 'radius', min: 4, max: 64, step: 1, value: screenRadius,
    format: (v) => formatNumber(v),
    onInput: (v) => {
      screenRadius = v;
      if (selected >= 0 && stage.view) {
        const radius = Math.max(1, Math.round(v / stage.view.scale));
        circles = circles.map((c, i) => (i === selected ? { ...c, radius } : c));
        changed();
      }
    },
  });
  const removeBtn = h('button', { type: 'button', dataset: { action: 'redeye-remove' }, on: { click: removeSelected } }, t('editor.redeye.remove'));
  const clearBtn = h('button', {
    type: 'button', dataset: { action: 'redeye-clear' },
    on: { click: () => { circles = []; selected = -1; changed(); } },
  }, t('editor.redeye.clear'));
  const panel = h('div', { class: 'stack editor-tool-panel', dataset: { tool: 'redeye' } },
    slider.el, count, h('div', { class: 'row' }, removeBtn, clearBtn),
    h('p', { class: 'muted small' }, t('editor.redeye.hint')));

  stage.setLayout(layout);
  return {
    id: 'redeye',
    label: 'editor.redeye',
    mode: 'result',
    panel,
    trial,
    get dirty() {
      return !sameDoc(trial(), doc);
    },
    apply() {
      const next = trial();
      return sameDoc(next, doc) ? null : next;
    },
    removeSelected,
    destroy() {
      stage.setLayout(null);
      stage.overlay.replaceChildren();
      stage.overlay.classList.remove('editor-overlay-active');
      delete stage.overlay.dataset.tool;
    },
  };
}
