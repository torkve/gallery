// 8d people hooks in the shared viewer (js/media/extensions.js): face boxes with
// names over the image (click: confirm / reject / assign / delete), drawing a manual
// face box, and the "people" slot of the info panel. Loaded at start-up.

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { hasRole } from '../../core/session.js';
import { bus, createStore } from '../../core/store.js';
import { openMenu } from '../../core/ui/menu.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { registerViewerAction, registerViewerOverlay, registerViewerSlot } from '../../media/extensions.js';
import { displayBoxToFace, faceBoxToDisplay } from '../editor/geometry.js';
import { fromEdits } from '../editor/model.js';
import { guessBasis } from '../editor/source.js';
import { assignToPerson, pickPersonDialog } from './common.js';
import './strings.js';

/** Viewer face UI state shared by the overlay and the actions. */
export const faceUi = createStore({ show: true, draw: false });

const VISIBLE = new Set(['confirmed', 'manual', 'suggested', 'detected']);
const MIN_DRAW = 8; // px

/** The edit document that maps face boxes onto the displayed rendition, or null (identity). */
export function displayDoc(detail) {
  if (!detail?.edits) return null;
  const basis = guessBasis(detail);
  if (!basis) return null;
  const doc = fromEdits(detail.edits, detail.orientation ?? 1, basis);
  // Orientation alone does not move boxes (they are normalised to the oriented image).
  if (!doc.crop && !doc.straighten) return null;
  return doc;
}

/** Face box → fractions of the displayed image (null when cropped away). */
export function boxOnDisplay(box, doc) {
  if (!doc) return box;
  return faceBoxToDisplay(box, doc);
}

// Slot refreshers by media id, so the overlay can re-render the info panel.
const slotRefresh = new Map();

function faceLabel(f) {
  if (f.state === 'suggested' && f.person_name) return t('people.viewer.suggested', { name: f.person_name });
  return f.person_name ?? t('people.viewer.unknown');
}

registerViewerOverlay({
  id: 'faces',
  order: 10,
  create({ item, detail, api, scope }) {
    const editor = hasRole('editor');
    const mediaId = item.id;
    let faces = (detail?.faces ?? []).filter((f) => VISIBLE.has(f.state));
    let doc = displayDoc(detail);
    let box = null;
    const el = h('div', { class: 'faces-overlay', dataset: { testid: 'faces-overlay' } });
    const layer = h('div', { class: 'faces-layer' });
    const drawRect = h('div', { class: 'face-box face-box-drawing', hidden: true });
    const hint = h('div', { class: 'faces-hint', hidden: true, role: 'status' }, t('people.viewer.drawHint'));
    el.append(layer, drawRect, hint);

    async function reload() {
      try {
        const d = await api.get(`/media/${mediaId}`);
        faces = (d.faces ?? []).filter((f) => VISIBLE.has(f.state));
        doc = displayDoc(d);
        render();
        slotRefresh.get(mediaId)?.();
        bus.emit('media:changed', { ids: [mediaId] });
      } catch (e) {
        toastError(e);
      }
    }

    async function act(fn) {
      try {
        await fn();
        await reload();
      } catch (e) {
        toastError(e);
      }
    }

    async function assign(f) {
      const target = await pickPersonDialog({ api, title: t('people.viewer.assign') });
      if (!target) return;
      await act(() => assignToPerson(api, { faces: [f.id] }, target));
    }

    function menu(anchor, f) {
      if (!editor) return;
      const items = [];
      if (f.state === 'suggested' && f.person_name) {
        items.push({ label: t('people.viewer.confirm', { name: f.person_name }), run: () => act(() => api.post(`/faces/${f.id}/confirm`, {})) });
        items.push({ label: t('people.viewer.reject', { name: f.person_name }), run: () => act(() => api.post(`/faces/${f.id}/reject`, {})) });
      }
      if ((f.state === 'confirmed' || f.state === 'manual') && f.person_name) {
        items.push({ label: t('people.viewer.reject', { name: f.person_name }), run: () => act(() => api.post(`/faces/${f.id}/reject`, {})) });
      }
      items.push({ label: t(f.person_id ? 'people.viewer.reassign' : 'people.viewer.assign'), run: () => assign(f) });
      items.push({ separator: true });
      items.push({ label: t('people.viewer.delete'), danger: true, run: () => act(() => api.del(`/faces/${f.id}`)) });
      openMenu(anchor, items);
    }

    function place(node, b) {
      node.style.setProperty('--fx', `${box.x + b.x * box.w}px`);
      node.style.setProperty('--fy', `${box.y + b.y * box.h}px`);
      node.style.setProperty('--fw', `${b.w * box.w}px`);
      node.style.setProperty('--fh', `${b.h * box.h}px`);
    }

    function render() {
      el.hidden = !faceUi.get().show && !faceUi.get().draw;
      el.classList.toggle('drawing', faceUi.get().draw);
      hint.hidden = !faceUi.get().draw;
      if (!box) return;
      const nodes = [];
      for (const f of faces) {
        const b = boxOnDisplay(f.box, doc);
        if (!b) continue;
        const label = faceLabel(f);
        const node = h('button', {
          type: 'button',
          class: ['face-box', `face-${f.state}`],
          'aria-label': f.person_name ? t('people.viewer.faceOf', { name: label }) : t('people.viewer.faceUnknown'),
          dataset: { faceId: f.id, state: f.state },
          on: {
            pointerdown: (e) => e.stopPropagation(),
            click: (e) => {
              e.stopPropagation();
              menu(node, f);
            },
          },
        }, h('span', { class: 'face-label' }, label));
        place(node, b);
        nodes.push(node);
      }
      layer.replaceChildren(...nodes);
    }

    // Drawing a manual box.
    let drag = null;
    const local = (e) => {
      const r = el.getBoundingClientRect();
      return [e.clientX - r.left, e.clientY - r.top];
    };
    const clampToImage = ([x, y]) => [Math.min(box.x + box.w, Math.max(box.x, x)), Math.min(box.y + box.h, Math.max(box.y, y))];
    el.addEventListener('pointerdown', (e) => {
      if (!faceUi.get().draw || !box || e.button !== 0) return;
      e.preventDefault();
      e.stopPropagation();
      el.setPointerCapture(e.pointerId);
      const p = clampToImage(local(e));
      drag = { x0: p[0], y0: p[1], x1: p[0], y1: p[1] };
    });
    el.addEventListener('pointermove', (e) => {
      if (!drag) return;
      e.stopPropagation();
      [drag.x1, drag.y1] = clampToImage(local(e));
      drawRect.hidden = false;
      drawRect.style.setProperty('--fx', `${Math.min(drag.x0, drag.x1)}px`);
      drawRect.style.setProperty('--fy', `${Math.min(drag.y0, drag.y1)}px`);
      drawRect.style.setProperty('--fw', `${Math.abs(drag.x1 - drag.x0)}px`);
      drawRect.style.setProperty('--fh', `${Math.abs(drag.y1 - drag.y0)}px`);
    });
    const finish = async (e) => {
      if (!drag) return;
      e.stopPropagation();
      const d = drag;
      drag = null;
      drawRect.hidden = true;
      const w = Math.abs(d.x1 - d.x0);
      const hh = Math.abs(d.y1 - d.y0);
      if (w < MIN_DRAW || hh < MIN_DRAW) return;
      const disp = { x: (Math.min(d.x0, d.x1) - box.x) / box.w, y: (Math.min(d.y0, d.y1) - box.y) / box.h, w: w / box.w, h: hh / box.h };
      const faceBox = doc ? displayBoxToFace(disp, doc) : disp;
      faceUi.set({ draw: false });
      try {
        const face = await api.post(`/media/${mediaId}/faces`, { box: faceBox });
        toast(t('people.viewer.added'), { type: 'success' });
        await reload();
        await assign(face);
      } catch (err) {
        toastError(err);
      }
    };
    el.addEventListener('pointerup', finish);
    el.addEventListener('pointercancel', () => {
      drag = null;
      drawRect.hidden = true;
    });
    const onKey = (e) => {
      if (e.key === 'Escape' && faceUi.get().draw) {
        e.preventDefault();
        e.stopPropagation();
        faceUi.set({ draw: false });
      }
    };
    document.addEventListener('keydown', onKey, true);
    scope.add(() => document.removeEventListener('keydown', onKey, true));
    scope.add(faceUi.subscribe(() => render()));
    scope.add(() => faceUi.set({ draw: false }));

    render();
    return {
      el,
      layout(b) {
        box = b;
        render();
      },
      destroy() {
        el.remove();
      },
    };
  },
});

registerViewerAction({
  id: 'people.toggleFaces',
  label: 'people.viewer.toggle',
  icon: 'people',
  order: 60,
  role: 'viewer',
  available: ({ item }) => item?.kind !== 'video',
  run: () => faceUi.set({ show: !faceUi.get().show }),
});

registerViewerAction({
  id: 'people.drawFace',
  label: 'people.viewer.draw',
  icon: 'plus',
  order: 61,
  role: 'editor',
  available: ({ item }) => item?.kind !== 'video',
  run: () => faceUi.set({ draw: !faceUi.get().draw, show: true }),
});

registerViewerSlot('people', ({ item, detail, scope, refresh }) => {
  slotRefresh.set(item.id, refresh);
  scope.add(() => {
    if (slotRefresh.get(item.id) === refresh) slotRefresh.delete(item.id);
  });
  const named = (detail?.faces ?? []).filter((f) => f.person_id && (f.state === 'confirmed' || f.state === 'manual'));
  const seen = new Map();
  for (const f of named) if (!seen.has(f.person_id)) seen.set(f.person_id, f.person_name);
  const suggested = (detail?.faces ?? []).filter((f) => f.state === 'suggested' && f.person_name);
  return h('div', { class: 'viewer-people', dataset: { slot: 'people' } },
    h('h3', { class: 'viewer-slot-title' }, t('people.viewer.faces')),
    seen.size
      ? h('ul', { class: 'chips' }, Array.from(seen.entries()).map(([id, name]) => h('li', null, h('a', { class: 'chip', href: `/people/${id}` }, name ?? t('people.unnamed')))))
      : h('p', { class: 'muted small' }, t('people.viewer.none')),
    suggested.length ? h('p', { class: 'muted small' }, suggested.map((f) => t('people.viewer.suggested', { name: f.person_name })).join(', ')) : null);
});
