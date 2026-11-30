// A small floating upload status (bottom-left) while uploads run and the user is
// on another page: "Uploading 3 of 10 · 45 %", linking to /upload. It also warns
// before leaving the page with transfers in flight.

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { currentRoute } from '../../core/router.js';
import { bus } from '../../core/store.js';
import { uploads } from './engine.js';
import './strings.js';

let installed = false;

export function installIndicator() {
  if (installed) return;
  installed = true;
  const bar = h('span', { class: 'upload-pill-bar' });
  const text = h('span', { class: 'upload-pill-text' });
  const pill = h('a', { href: '/upload', class: 'upload-pill', hidden: true, dataset: { testid: 'upload-pill' } },
    icon('upload'), text, h('span', { class: 'upload-pill-track', 'aria-hidden': 'true' }, bar));
  document.body.append(pill);
  let doneTimer = null;

  const render = () => {
    const s = uploads.summary();
    const onPage = currentRoute()?.record.pattern === '/upload';
    const busy = s.active > 0 || s.waiting > 0;
    if (!s.files || onPage || (!busy && !doneTimer)) {
      pill.hidden = true;
      return;
    }
    pill.hidden = false;
    bar.style.setProperty('--p', String(Math.round(s.progress * 100)));
    if (busy) {
      text.textContent = s.waiting && !s.active
        ? t('upload.pill.waiting', { count: s.waiting })
        : t('upload.pill.busy', { done: s.settled, total: s.files, percent: Math.round(s.progress * 100) });
    } else {
      text.textContent = s.failed ? t('upload.pill.failed', { count: s.failed }) : t('upload.pill.done', { count: s.settled });
    }
  };

  let wasBusy = false;
  uploads.subscribe(() => {
    const s = uploads.summary();
    const busy = s.active > 0;
    if (wasBusy && !busy) {
      // Show "done" for a while, then hide.
      clearTimeout(doneTimer);
      doneTimer = setTimeout(() => {
        doneTimer = null;
        render();
      }, 8000);
    }
    wasBusy = busy;
    render();
  });
  bus.on('route:changed', render);
  window.addEventListener('beforeunload', (e) => {
    const s = uploads.summary();
    if (s.active > 0) {
      e.preventDefault();
      e.returnValue = '';
    }
  });
  render();
}
