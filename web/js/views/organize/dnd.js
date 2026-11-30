// Drag and drop of media between views (8c side).
//
// A drag of grid items carries the selected ids as JSON under MEDIA_MIME
// (`application/x-gallery-media+json`, `{"ids": [1, 2]}`). Drop targets:
// event cards (move into that event), the sidebar's Events entry (pick an event)
// and Tags entry (tag editor). `setMediaDrag(dataTransfer, ids)` is what a drag
// source calls; `mediaDropTarget(el, onDrop)` turns an element into a target.

export const MEDIA_MIME = 'application/x-gallery-media+json';

let current = null; // ids of the drag in progress (dragover cannot read the data)

/** Puts media ids on a drag (call from a dragstart handler). */
export function setMediaDrag(dt, ids) {
  const list = Array.from(ids).map(Number).filter((n) => Number.isInteger(n) && n > 0);
  current = list;
  dt.setData(MEDIA_MIME, JSON.stringify({ ids: list }));
  dt.setData('text/plain', list.map((id) => `#${id}`).join(' '));
  dt.effectAllowed = 'move';
  document.documentElement.classList.add('dragging-media');
}

/** Ids of the media drag in progress, or null. */
export function currentMediaDrag() {
  return current;
}

document.addEventListener('dragend', () => {
  current = null;
  document.documentElement.classList.remove('dragging-media');
}, true);
document.addEventListener('drop', () => {
  // dragend may not fire when the source element was removed meanwhile.
  setTimeout(() => {
    current = null;
    document.documentElement.classList.remove('dragging-media');
  }, 0);
}, true);

function readIds(dt) {
  try {
    const v = JSON.parse(dt.getData(MEDIA_MIME) || 'null');
    if (Array.isArray(v?.ids)) return v.ids.map(Number).filter((n) => Number.isInteger(n) && n > 0);
  } catch {
    // fall through
  }
  return current;
}

/** Whether a drag event carries media ids. */
export function isMediaDrag(e) {
  return !!e.dataTransfer && Array.from(e.dataTransfer.types || []).includes(MEDIA_MIME);
}

/**
 * Makes `el` a drop target for media drags; `onDrop(ids, event)` runs on drop.
 * Returns a function removing the listeners.
 */
export function mediaDropTarget(el, onDrop) {
  let depth = 0;
  const over = (e) => {
    if (!isMediaDrag(e)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'move';
  };
  const enter = (e) => {
    if (!isMediaDrag(e)) return;
    depth += 1;
    el.classList.add('drop-target-active');
  };
  const leave = (e) => {
    if (!isMediaDrag(e)) return;
    depth = Math.max(0, depth - 1);
    if (!depth) el.classList.remove('drop-target-active');
  };
  const drop = (e) => {
    if (!isMediaDrag(e)) return;
    e.preventDefault();
    e.stopPropagation();
    depth = 0;
    el.classList.remove('drop-target-active');
    const ids = readIds(e.dataTransfer);
    if (ids?.length) onDrop(ids, e);
  };
  el.addEventListener('dragover', over);
  el.addEventListener('dragenter', enter);
  el.addEventListener('dragleave', leave);
  el.addEventListener('drop', drop);
  return () => {
    el.removeEventListener('dragover', over);
    el.removeEventListener('dragenter', enter);
    el.removeEventListener('dragleave', leave);
    el.removeEventListener('drop', drop);
  };
}
