// Toast notifications (bottom-right on desktop, full width on phones).
//
//   toast(t('settings.saved'));
//   toast(t('media.trashed', { count }), { action: { label: t('common.undo'), run: undo } });
//   toastError(err);   // any error → localized message, type "error"

import { h } from '../dom.js';
import { errorMessage } from '../errors.js';
import { t } from '../i18n.js';
import { icon } from '../icons.js';

const MAX = 4;

/**
 * Shows a toast; returns { close }.
 * @param {string} message
 * @param {{ type?: 'info'|'success'|'error', timeout?: number, action?: { label: string, run: () => void } }} [opts]
 */
export function toast(message, { type = 'info', timeout, action } = {}) {
  const region = document.getElementById('toasts');
  if (!region) return { close() {} };
  const duration = timeout ?? (type === 'error' ? 8000 : action ? 7000 : 4000);
  let timer = null;
  const close = () => {
    clearTimeout(timer);
    el.remove();
  };
  const el = h(
    'div',
    { class: ['toast', `toast-${type}`], role: type === 'error' ? 'alert' : 'status' },
    h('span', { class: 'toast-message' }, message),
    action &&
      h('button', {
        type: 'button',
        on: {
          click: () => {
            close();
            action.run();
          },
        },
      }, action.label),
    h('button', { type: 'button', class: 'icon-button', 'aria-label': t('common.dismiss'), on: { click: close } }, icon('close')),
  );
  region.append(el);
  while (region.children.length > MAX) region.firstElementChild.remove();
  if (duration > 0) {
    timer = setTimeout(close, duration);
    // Keep it while hovered or focused.
    el.addEventListener('pointerenter', () => clearTimeout(timer));
    el.addEventListener('focusin', () => clearTimeout(timer));
    el.addEventListener('pointerleave', () => {
      timer = setTimeout(close, 2000);
    });
  }
  return { close };
}

/** Shows an error toast with a localized message for `e` (aborts are ignored). */
export function toastError(e) {
  if (e?.name === 'AbortError') return { close() {} };
  console.error(e);
  return toast(errorMessage(e), { type: 'error' });
}
