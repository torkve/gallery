// Drag-and-drop upload anywhere in the app (editors): dropping files or folders
// from the desktop queues them in the upload engine, with the batch options set on
// the upload page. Drags that start inside the page (media tiles, tag rows) are
// ignored. Folders are walked with webkitGetAsEntry (Firefox, Chromium, Safari).

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { currentRoute, navigate } from '../../core/router.js';
import { hasRole, session } from '../../core/session.js';
import { toast } from '../../core/ui/toast.js';
import { uploads } from './engine.js';
import { batchOptions } from './options.js';
import './strings.js';

/** Reads all files of a directory entry (recursively), with relative paths. */
function readEntry(entry, prefix, out) {
  return new Promise((resolve) => {
    if (entry.isFile) {
      entry.file((file) => {
        out.push({ file, path: prefix + file.name });
        resolve();
      }, () => resolve());
    } else if (entry.isDirectory) {
      const reader = entry.createReader();
      const all = [];
      const next = () => reader.readEntries(async (batch) => {
        if (!batch.length) {
          for (const e of all) await readEntry(e, `${prefix}${entry.name}/`, out);
          resolve();
          return;
        }
        all.push(...batch);
        next();
      }, () => resolve());
      next();
    } else {
      resolve();
    }
  });
}

/** Files of a drop (folders expanded): [{ file, path }]. */
export async function filesFromDataTransfer(dt) {
  const items = Array.from(dt.items ?? []).filter((it) => it.kind === 'file');
  const entries = items.map((it) => (typeof it.webkitGetAsEntry === 'function' ? it.webkitGetAsEntry() : null));
  if (entries.length && entries.every(Boolean)) {
    const out = [];
    for (const e of entries) await readEntry(e, '', out);
    return out;
  }
  return Array.from(dt.files ?? []).map((file) => ({ file, path: file.name }));
}

/** Queues dropped/picked files; shows what happened. */
export function queueFiles(list) {
  if (!list.length) return;
  const files = list.map((x) => x.file);
  const res = uploads.add(files, { relPaths: list.map((x) => x.path), options: batchOptions() });
  const parts = [];
  if (res.added) parts.push(t('upload.toast.queued', { count: res.added }));
  if (res.reattached) parts.push(t('upload.toast.reattached', { count: res.reattached }));
  if (res.skipped) parts.push(t('upload.toast.skipped', { count: res.skipped }));
  const onPage = currentRoute()?.record.pattern === '/upload';
  toast(parts.join(' · ') || t('upload.toast.nothing'), {
    type: res.added || res.reattached ? 'success' : 'info',
    action: onPage ? undefined : { label: t('upload.toast.show'), run: () => navigate('/upload') },
  });
}

let installed = false;

export function installDropzone() {
  if (installed) return;
  installed = true;
  const overlay = h('div', { class: 'drop-overlay', hidden: true, 'aria-hidden': 'true' },
    h('div', { class: 'drop-overlay-inner' }, icon('upload'), h('p', null, t('upload.drop.overlay'))));
  document.body.append(overlay);
  let depth = 0;
  let internal = false;

  const eligible = (e) => {
    if (internal || !session.get().user || !hasRole('editor')) return false;
    if (currentRoute()?.record.meta.public) return false;
    return Array.from(e.dataTransfer?.types ?? []).includes('Files');
  };
  const hide = () => {
    depth = 0;
    overlay.hidden = true;
  };

  document.addEventListener('dragstart', () => {
    internal = true;
  });
  // Capture phase: a drop target stopping propagation must not keep the flag set.
  document.addEventListener('dragend', () => {
    internal = false;
    hide();
  }, true);
  document.addEventListener('drop', () => {
    setTimeout(() => {
      internal = false;
    }, 0);
  }, true);
  // No pointer events happen during a drag: the next press means it is over even
  // when its dragend never arrived (the dragged element left the DOM).
  document.addEventListener('pointerdown', () => {
    internal = false;
  }, true);
  window.addEventListener('dragenter', (e) => {
    if (!eligible(e)) return;
    depth += 1;
    overlay.querySelector('p').textContent = t('upload.drop.overlay');
    overlay.hidden = false;
  });
  window.addEventListener('dragleave', (e) => {
    if (!eligible(e)) return;
    depth = Math.max(0, depth - 1);
    if (!depth) overlay.hidden = true;
  });
  window.addEventListener('dragover', (e) => {
    if (!eligible(e)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'copy';
  });
  window.addEventListener('drop', async (e) => {
    if (!eligible(e)) {
      internal = false;
      return;
    }
    e.preventDefault();
    hide();
    const list = await filesFromDataTransfer(e.dataTransfer);
    queueFiles(list);
  });
}
