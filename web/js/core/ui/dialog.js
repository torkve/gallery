// Modal dialogs on the native <dialog> element (focus trapping, Escape, ::backdrop).
//
//   const ok = await confirmDialog({ title: t('x'), message: t('y'), confirm: t('common.delete'), danger: true });
//   const name = await promptDialog({ title: t('x'), label: t('name'), value: 'Pixel' });   // null if cancelled
//
//   const d = openDialog({
//     title: t('x'),
//     content: (close) => h('p', null, '…'),      // Node or function(close) → Node
//     actions: [{ label: t('common.close'), value: null }, { label: t('common.ok'), value: 'ok', primary: true }],
//   });
//   const value = await d.result;                  // the clicked action's value, or null (Escape/✕)
//
// Focus returns to the element that was focused before the dialog opened.
// Content components that need cleanup return { el, destroy } from the content
// function; destroy() runs when the dialog closes.

import { h, focus } from '../dom.js';
import { t } from '../i18n.js';
import { icon } from '../icons.js';
import { toInstance } from '../component.js';
import { bus } from '../store.js';
import { field } from './form.js';

/**
 * Opens a modal dialog.
 * @param {object} opts
 * @param {string} opts.title
 * @param {Node|((close: (v?: any) => void) => Node|{el: Node, destroy: Function})} opts.content
 * @param {Array<{label: string, value?: any, primary?: boolean, danger?: boolean, run?: () => any}>} [opts.actions]
 * @param {boolean} [opts.dismissible=true]  Escape / close button allowed
 * @param {boolean} [opts.wide=false]
 * @returns {{ el: HTMLDialogElement, close: (value?: any) => void, result: Promise<any> }}
 */
export function openDialog({ title, content, actions = [], dismissible = true, wide = false, onClose }) {
  const previous = document.activeElement;
  let resolve;
  const result = new Promise((r) => {
    resolve = r;
  });
  let closed = false;
  let inner = null;

  // Navigation leaves the view that opened the dialog: close it. A non-dismissible
  // dialog (one-time secrets) survives back/forward so its content is not lost.
  const offLeaving = bus.on('route:leaving', ({ popstate }) => {
    if (!popstate || dismissible) close(null);
  });

  const titleId = `dlg-title-${Math.random().toString(36).slice(2)}`;
  const dialog = h('dialog', { class: ['dialog', wide && 'dialog-wide'], 'aria-labelledby': titleId });

  const close = (value = null) => {
    if (closed) return;
    closed = true;
    try {
      inner?.destroy();
    } catch (e) {
      console.error(e);
    }
    offLeaving();
    if (dialog.open) dialog.close();
    dialog.remove();
    onClose?.(value);
    resolve(value);
    if (previous instanceof HTMLElement && previous.isConnected) focus(previous);
  };

  inner = toInstance(typeof content === 'function' ? content(close) : content);
  const body = h('div', { class: 'dialog-body' }, inner.el);
  const buttons = actions.map((a) =>
    h('button', {
      type: 'button',
      class: [a.primary && 'primary', a.danger && 'danger'],
      on: {
        click: async () => {
          if (a.run) {
            const r = await a.run();
            if (r === false) return;
          }
          close(a.value ?? null);
        },
      },
    }, a.label),
  );

  dialog.append(
    h('div', { class: 'dialog-inner' },
      h('div', { class: 'dialog-header' },
        h('h2', { id: titleId }, title),
        dismissible && h('button', {
          type: 'button',
          class: 'icon-button',
          'aria-label': t('common.close'),
          on: { click: () => close(null) },
        }, icon('close')),
      ),
      body,
      buttons.length ? h('div', { class: 'dialog-actions' }, buttons) : null,
    ),
  );

  dialog.addEventListener('cancel', (e) => {
    e.preventDefault();
    if (dismissible) close(null);
  });
  // The browser may still close a <dialog> natively (e.g. a repeated Escape):
  // always settle the promise and run the cleanup.
  dialog.addEventListener('close', () => close(null));
  // Backdrop click dismisses, but only when both press and release were on the
  // backdrop (dragging a text selection out of an input must not close it).
  let pressedOnBackdrop = false;
  dialog.addEventListener('pointerdown', (e) => {
    pressedOnBackdrop = e.target === dialog;
  });
  dialog.addEventListener('click', (e) => {
    if (e.target === dialog && pressedOnBackdrop && dismissible) close(null);
    pressedOnBackdrop = false;
  });

  document.body.append(dialog);
  dialog.showModal();
  const autofocus = dialog.querySelector('[autofocus]') ?? dialog.querySelector('.dialog-body input, .dialog-body select, .dialog-body textarea') ?? buttons.find((b) => b.classList.contains('primary')) ?? buttons[0];
  if (autofocus) focus(autofocus);
  return { el: dialog, close, result };
}

/** Yes/no question; resolves to true when confirmed. */
export async function confirmDialog({ title, message, confirm, cancel, danger = false }) {
  const d = openDialog({
    title,
    content: h('p', null, message),
    actions: [
      { label: cancel ?? t('common.cancel'), value: false },
      { label: confirm ?? t('common.ok'), value: true, primary: true, danger },
    ],
  });
  return (await d.result) === true;
}

/** Information with one button. */
export async function alertDialog({ title, message, content }) {
  const d = openDialog({
    title,
    content: content ?? h('p', null, message),
    actions: [{ label: t('common.ok'), value: true, primary: true }],
  });
  await d.result;
}

/** Asks for one line of text; resolves to the string or null when cancelled. */
export async function promptDialog({ title, label, value = '', confirm, required = true, maxLength, autocomplete = 'off', hint }) {
  let input;
  const d = openDialog({
    title,
    content: (close) => {
      const f = field({ label, name: 'value', value, required, autocomplete, hint, attrs: { maxlength: maxLength } });
      input = f.input;
      return h('form', {
        class: 'form',
        on: {
          submit: (e) => {
            e.preventDefault();
            if (input.reportValidity()) close(input.value.trim());
          },
        },
      }, f.el);
    },
    actions: [
      { label: t('common.cancel'), value: null },
      {
        label: confirm ?? t('common.ok'),
        primary: true,
        run: () => {
          if (!input.reportValidity()) return false;
          d.close(input.value.trim());
          return false;
        },
      },
    ],
  });
  return d.result;
}
