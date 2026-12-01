// Extension registries of the media grid and viewer (see js/media/README.txt).
//
// 8c and 8d register their bulk actions, viewer actions, info-panel slots and image
// overlays here at module load time; the grid and viewer read the registries each
// time they render, so registration order relative to them does not matter.

const bulkActions = new Map();
const viewerActions = new Map();
const viewerSlots = new Map();
const viewerOverlays = new Map();
const listeners = new Set();

function changed(kind) {
  for (const fn of Array.from(listeners)) {
    try {
      fn(kind);
    } catch (e) {
      console.error('extension listener failed', e);
    }
  }
}

function requireId(def, what) {
  if (!def || typeof def.id !== 'string' || !def.id) throw new TypeError(`${what}: id is required`);
}

/**
 * Registers (or replaces) a bulk action.
 * @param {{ id: string, label: string, icon?: string, group?: string, order?: number,
 *           role?: 'viewer'|'editor'|'admin', danger?: boolean,
 *           available?: (c: {context: string, selection: object}) => boolean,
 *           disabled?: (c: {context: string, selection: object}) => boolean,
 *           disabledHint?: string,
 *           run: (c: {ids: number[], api: object, selection: object, source: object,
 *                     context: string}) => any }} def
 * @returns {() => void} unregister
 */
export function registerBulkAction(def) {
  requireId(def, 'registerBulkAction');
  if (typeof def.run !== 'function') throw new TypeError('registerBulkAction: run is required');
  bulkActions.set(def.id, { group: 'organize', order: 100, role: 'editor', ...def });
  changed('bulk');
  return () => {
    if (bulkActions.get(def.id)?.run === def.run) {
      bulkActions.delete(def.id);
      changed('bulk');
    }
  };
}

const GROUP_ORDER = ['rate', 'organize', 'people', 'location', 'file', 'danger'];

/** Registered bulk actions, sorted by group then order. */
export function listBulkActions() {
  const rank = (g) => {
    const i = GROUP_ORDER.indexOf(g);
    return i < 0 ? GROUP_ORDER.length : i;
  };
  return Array.from(bulkActions.values()).sort(
    (a, b) => rank(a.group) - rank(b.group) || a.order - b.order || a.id.localeCompare(b.id),
  );
}

/**
 * Registers a viewer toolbar action (and optional shortcut while the viewer is open).
 * @param {{ id: string, label: string, icon?: string, order?: number, role?: string,
 *           shortcut?: string, available?: (c: {item, detail}) => boolean,
 *           run: (c: {item, detail, api, viewer}) => any }} def
 */
export function registerViewerAction(def) {
  requireId(def, 'registerViewerAction');
  if (typeof def.run !== 'function') throw new TypeError('registerViewerAction: run is required');
  viewerActions.set(def.id, { order: 100, role: 'viewer', ...def });
  changed('viewerAction');
  return () => {
    if (viewerActions.get(def.id)?.run === def.run) {
      viewerActions.delete(def.id);
      changed('viewerAction');
    }
  };
}

export function listViewerActions() {
  return Array.from(viewerActions.values()).sort((a, b) => a.order - b.order || a.id.localeCompare(b.id));
}

/** Info-panel slots that may be replaced: 'tags', 'event', 'map', 'people'. */
export const VIEWER_SLOTS = ['tags', 'event', 'map', 'people'];

/**
 * Replaces an info-panel slot renderer.
 * @param {string} slot one of VIEWER_SLOTS
 * @param {(c: {item, detail, api, scope, refresh}) => Node|null} render
 */
export function registerViewerSlot(slot, render) {
  if (!VIEWER_SLOTS.includes(slot)) throw new TypeError(`registerViewerSlot: unknown slot ${slot}`);
  if (typeof render !== 'function') throw new TypeError('registerViewerSlot: render must be a function');
  viewerSlots.set(slot, render);
  changed('viewerSlot');
  return () => {
    if (viewerSlots.get(slot) === render) {
      viewerSlots.delete(slot);
      changed('viewerSlot');
    }
  };
}

export function viewerSlot(slot) {
  return viewerSlots.get(slot) ?? null;
}

/**
 * Registers an overlay drawn over the displayed image (face boxes, …).
 * @param {{ id: string, order?: number,
 *           create: (c: {item, detail, api, scope}) => { el: Element, layout?(box): void, destroy?(): void } | null }} def
 */
export function registerViewerOverlay(def) {
  requireId(def, 'registerViewerOverlay');
  if (typeof def.create !== 'function') throw new TypeError('registerViewerOverlay: create is required');
  viewerOverlays.set(def.id, { order: 100, ...def });
  changed('viewerOverlay');
  return () => {
    if (viewerOverlays.get(def.id)?.create === def.create) {
      viewerOverlays.delete(def.id);
      changed('viewerOverlay');
    }
  };
}

export function listViewerOverlays() {
  return Array.from(viewerOverlays.values()).sort((a, b) => a.order - b.order || a.id.localeCompare(b.id));
}

// Dragging grid tiles (added by 8c: drop the selection on an event card or on the
// sidebar's Events / Tags entries). Without a registered handler tiles are not
// draggable. `enabled({ context })` is asked on each press; `start({ ids, dataTransfer,
// context })` fills the drag data (ids: the selection when the dragged tile is
// selected, else just that tile).
let mediaDrag = null;

/**
 * @param {{ enabled?: (c: {context: string}) => boolean, start: (c: {ids: number[], dataTransfer: DataTransfer, context: string}) => void }} def
 * @returns {() => void} unregister
 */
export function registerMediaDrag(def) {
  if (!def || typeof def.start !== 'function') throw new TypeError('registerMediaDrag: start is required');
  mediaDrag = def;
  changed('mediaDrag');
  return () => {
    if (mediaDrag === def) {
      mediaDrag = null;
      changed('mediaDrag');
    }
  };
}

/** The registered media-drag handler, or null. */
export function mediaDragHandler() {
  return mediaDrag;
}

/** Subscribes to registry changes (the open grid/viewer re-render); returns unsubscribe. */
export function onExtensionsChanged(fn) {
  listeners.add(fn);
  return () => listeners.delete(fn);
}
