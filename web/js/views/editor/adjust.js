// Colour adjustment panel: Shotwell's sliders, levels (tone expansion) over a
// histogram, enhance and reset. Dragging a slider previews live (client colour
// approximation); releasing it commits one undo step.

import { h, uid } from '../../core/dom.js';
import { formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { IDENTITY_ADJUSTMENTS, RANGES, isIdentityAdjustments } from './colour.js';
import { makeRange } from './tools.js';

const ORDER = ['exposure', 'contrast', 'saturation', 'tint', 'temperature', 'shadows', 'highlights'];

/**
 * @param {object} o
 * @param {() => object} o.current     current committed adjustments
 * @param {(adj: object|null) => void} o.preview  live preview (null = stop previewing)
 * @param {(adj: object, label?: string) => void} o.commit
 * @param {() => Promise<void>} o.enhance
 * @param {boolean} o.readOnly
 */
export function createAdjustPanel({ current, preview, commit, enhance, readOnly }) {
  let working = { ...current(), expansion: { ...current().expansion } };
  const fmt = (v) => formatNumber(Math.round(v * 10) / 10);
  const sliders = {};
  for (const k of ORDER) {
    const [min, max] = RANGES[k];
    sliders[k] = makeRange({
      label: t(`editor.adj.${k}`), name: k, min, max, step: 0.1, value: working[k] ?? 0, format: fmt,
      onInput: (v) => {
        working = { ...working, [k]: v };
        preview(working);
      },
      onChange: (v) => {
        working = { ...working, [k]: v };
        commit(working);
      },
    });
    sliders[k].input.disabled = readOnly;
  }

  // Levels: two ranges over a histogram canvas.
  const histCanvas = h('canvas', { class: 'editor-histogram', width: 256, height: 80, role: 'img', 'aria-label': t('editor.adj.histogram') });
  const black = makeRange({
    label: t('editor.adj.black'), name: 'black', min: 0, max: 254, step: 1, value: working.expansion.black, format: (v) => String(v),
    onInput: (v) => setLevels(v, null, false),
    onChange: (v) => setLevels(v, null, true),
  });
  const white = makeRange({
    label: t('editor.adj.white'), name: 'white', min: 1, max: 255, step: 1, value: working.expansion.white, format: (v) => String(v), resetValue: 255,
    onInput: (v) => setLevels(null, v, false),
    onChange: (v) => setLevels(null, v, true),
  });
  black.input.disabled = readOnly;
  white.input.disabled = readOnly;

  function setLevels(b, w, done) {
    let nb = b ?? working.expansion.black;
    let nw = w ?? working.expansion.white;
    if (nb >= nw) {
      if (b !== null) nw = Math.min(255, nb + 1);
      else nb = Math.max(0, nw - 1);
    }
    working = { ...working, expansion: { black: nb, white: nw } };
    black.set(nb);
    white.set(nw);
    drawHistogram(lastHist);
    if (done) commit(working);
    else preview(working);
  }

  let lastHist = null;
  function drawHistogram(hist) {
    lastHist = hist;
    const c = histCanvas.getContext('2d');
    const W = histCanvas.width;
    const H = histCanvas.height;
    c.clearRect(0, 0, W, H);
    if (!hist) return;
    let max = 1;
    for (const ch of [hist.r, hist.g, hist.b]) for (let i = 1; i < 255; i++) max = Math.max(max, ch[i]);
    c.globalCompositeOperation = 'lighter';
    const colours = { r: 'rgba(220,60,60,0.75)', g: 'rgba(60,180,60,0.75)', b: 'rgba(70,110,230,0.75)' };
    for (const key of ['r', 'g', 'b']) {
      c.fillStyle = colours[key];
      const ch = hist[key];
      for (let i = 0; i < 256; i++) {
        const v = Math.min(H, (ch[i] / max) * H);
        c.fillRect(i, H - v, 1, v);
      }
    }
    c.globalCompositeOperation = 'source-over';
    c.fillStyle = 'rgba(0,0,0,0.35)';
    c.fillRect(0, 0, working.expansion.black, H);
    c.fillRect(working.expansion.white + 1, 0, W - working.expansion.white - 1, H);
  }

  const resetBtn = h('button', {
    type: 'button', dataset: { action: 'adjust-reset' }, disabled: readOnly,
    on: { click: () => { set(IDENTITY_ADJUSTMENTS); commit(working); } },
  }, t('editor.reset'));
  const enhanceBtn = h('button', {
    type: 'button', dataset: { action: 'enhance' }, disabled: readOnly,
    on: {
      click: async () => {
        enhanceBtn.disabled = true;
        enhanceBtn.classList.add('busy');
        try {
          await enhance();
        } finally {
          enhanceBtn.disabled = readOnly;
          enhanceBtn.classList.remove('busy');
        }
      },
    },
  }, t('editor.enhance'));

  const levelsId = uid('levels');
  const el = h('div', { class: 'stack editor-tool-panel editor-adjust', dataset: { tool: 'adjust' } },
    ORDER.map((k) => sliders[k].el),
    h('fieldset', { class: 'editor-levels', 'aria-labelledby': levelsId },
      h('legend', { id: levelsId }, t('editor.adj.levels')),
      histCanvas, black.el, white.el),
    h('div', { class: 'row' }, enhanceBtn, resetBtn));

  function set(adj) {
    working = { ...IDENTITY_ADJUSTMENTS, ...adj, expansion: { ...IDENTITY_ADJUSTMENTS.expansion, ...(adj?.expansion ?? {}) } };
    for (const k of ORDER) sliders[k].set(working[k] ?? 0);
    black.set(working.expansion.black);
    white.set(working.expansion.white);
    drawHistogram(lastHist);
  }

  return {
    el,
    /** Sync the controls with the committed document (after undo/redo/enhance). */
    sync() {
      set(current());
    },
    histogram: drawHistogram,
    get identity() {
      return isIdentityAdjustments(working);
    },
  };
}
