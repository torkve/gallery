// 8c start-up hooks, imported once from js/routes.js (like 8d's register module):
// - bulk-bar actions and viewer slots (bulk.js), so they exist in every grid;
// - saved searches in the sidebar;
// - for editors: drag-and-drop upload anywhere, the floating upload status, and
//   resuming uploads interrupted by a reload;
// - media drops on the sidebar's Events (pick an event) and Tags (tag editor) entries;
// - "/" opens the search page with the search box focused.
// Everything heavier is loaded lazily, after the first view rendered.

import { api } from '../../core/api.js';
import { shortcut } from '../../core/keys.js';
import { navigate } from '../../core/router.js';
import { hasRole, session } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { toastError } from '../../core/ui/toast.js';
import '../search/strings.js';
import { isMediaDrag, MEDIA_MIME, currentMediaDrag } from './dnd.js';

import('./bulk.js').catch((e) => console.error('8c bulk actions failed to load', e));

let started = false;

function start() {
  if (started || !session.get().user) return;
  started = true;
  import('../search/sidebar.js').then((m) => m.installSearchSidebar()).catch((e) => console.error('saved searches sidebar failed', e));
  if (hasRole('editor')) startUploads();
}

let uploadsStarted = false;
function startUploads() {
  if (uploadsStarted) return;
  uploadsStarted = true;
  Promise.all([import('../upload/dropzone.js'), import('../upload/indicator.js'), import('../upload/engine.js')])
    .then(([dz, ind, eng]) => {
      dz.installDropzone();
      ind.installIndicator();
      const user = session.get().user;
      if (user) eng.uploads.restore(user.id).catch((e) => console.warn('upload restore failed', e));
    })
    .catch((e) => console.error('upload hooks failed', e));
}

bus.on('route:changed', start);
bus.on('auth:changed', ({ user }) => {
  if (user) {
    start();
    if (hasRole('editor')) startUploads();
  }
});

// Media dragged onto the sidebar entries.
function navTarget(e) {
  const a = e.target instanceof Element ? e.target.closest('#nav a[data-nav="events"], #nav a[data-nav="tags"]') : null;
  return a && isMediaDrag(e) && hasRole('editor') ? a : null;
}
document.addEventListener('dragover', (e) => {
  const a = navTarget(e);
  if (!a) return;
  e.preventDefault();
  e.dataTransfer.dropEffect = 'move';
  a.classList.add('drop-target-active');
});
document.addEventListener('dragleave', (e) => {
  const a = navTarget(e);
  if (a && !a.contains(e.relatedTarget)) a.classList.remove('drop-target-active');
});
document.addEventListener('drop', (e) => {
  const a = navTarget(e);
  if (!a) return;
  e.preventDefault();
  a.classList.remove('drop-target-active');
  let ids = null;
  try {
    ids = JSON.parse(e.dataTransfer.getData(MEDIA_MIME) || 'null')?.ids ?? null;
  } catch {
    ids = null;
  }
  ids = ids ?? currentMediaDrag();
  if (!ids?.length) return;
  if (a.dataset.nav === 'events') {
    import('../events/actions.js').then((m) => m.moveToEvent(api, ids)).catch(toastError);
  } else {
    import('../tags/editor.js').then((m) => m.openTagEditor({ api, ids })).catch(toastError);
  }
});

shortcut('/', () => {
  if (!session.get().user) return false;
  navigate('/searches').then(() => document.querySelector('.adhoc-text')?.focus());
  return true;
}, { description: 'search.shortcut.focus', group: 'shortcuts.group.general' });
