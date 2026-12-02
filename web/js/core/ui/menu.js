// Popup menus (role="menu") anchored to a button.
//
//   const btn = menuButton({ label: t('common.more'), icon: 'more', items: () => [
//     { label: t('common.rename'), run: rename },
//     { separator: true },
//     { label: t('common.delete'), run: remove, danger: true },
//   ]});
//
// Keyboard: ArrowUp/ArrowDown/Home/End move, Enter/Space activate, Escape/Tab close.
// Clicking outside closes. Focus returns to the anchor.

import { h, focus } from '../dom.js';
import { icon } from '../icons.js';

let openMenuEl = null;

/** Closes the open menu, if any. */
export function closeMenu() {
  openMenuEl?._close?.();
}

/**
 * Opens a menu under `anchor`.
 * @param {HTMLElement} anchor
 * @param {Array<{label?: string, run?: Function, danger?: boolean, disabled?: boolean, separator?: boolean, heading?: string}>} items
 */
export function openMenu(anchor, items) {
  closeMenu();
  const buttons = [];
  const menu = h('ul', { class: 'menu', role: 'menu' });
  for (const item of items) {
    if (item.separator) {
      menu.append(h('li', { role: 'separator' }));
    } else if (item.heading) {
      menu.append(h('li', { class: 'menu-label', role: 'presentation' }, item.heading));
    } else {
      const b = h('button', {
        type: 'button',
        role: 'menuitem',
        class: [item.danger && 'danger'],
        disabled: !!item.disabled,
        tabindex: '-1',
        on: {
          click: () => {
            close();
            item.run?.();
          },
        },
      }, item.icon ? icon(item.icon) : null, item.label);
      buttons.push(b);
      menu.append(h('li', { role: 'presentation' }, b));
    }
  }

  const onDocPointer = (e) => {
    if (!menu.contains(e.target) && e.target !== anchor && !anchor.contains(e.target)) close();
  };
  const onKey = (e) => {
    const enabled = buttons.filter((b) => !b.disabled);
    const i = enabled.indexOf(document.activeElement);
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      focus(enabled[(i + 1) % enabled.length]);
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      focus(enabled[(i - 1 + enabled.length) % enabled.length]);
    } else if (e.key === 'Home') {
      e.preventDefault();
      focus(enabled[0]);
    } else if (e.key === 'End') {
      e.preventDefault();
      focus(enabled[enabled.length - 1]);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      close();
      focus(anchor);
    } else if (e.key === 'Tab') {
      close();
    }
  };
  const reposition = () => {
    const r = anchor.getBoundingClientRect();
    const mw = menu.offsetWidth;
    const mh = menu.offsetHeight;
    let left = Math.min(r.left, window.innerWidth - mw - 8);
    if (r.right - mw > 8 && r.left + mw > window.innerWidth - 8) left = r.right - mw;
    let top = r.bottom + 4;
    if (top + mh > window.innerHeight - 8 && r.top - mh - 4 > 8) top = r.top - mh - 4;
    // Fits neither below nor above: keep it on screen (it scrolls when taller).
    if (top + mh > window.innerHeight - 8) top = window.innerHeight - mh - 8;
    menu.style.setProperty('left', `${Math.max(8, left)}px`);
    menu.style.setProperty('top', `${Math.max(8, top)}px`);
  };

  function close() {
    if (!menu.isConnected) return;
    menu.remove();
    anchor.setAttribute('aria-expanded', 'false');
    document.removeEventListener('pointerdown', onDocPointer, true);
    window.removeEventListener('resize', close);
    window.removeEventListener('scroll', reposition, true);
    if (openMenuEl === menu) openMenuEl = null;
  }
  menu._close = close;
  menu.addEventListener('keydown', onKey);

  // Inside an open modal dialog the menu must live in the dialog (top layer).
  const host = anchor.closest('dialog[open]') ?? document.body;
  host.append(menu);
  openMenuEl = menu;
  anchor.setAttribute('aria-expanded', 'true');
  reposition();
  document.addEventListener('pointerdown', onDocPointer, true);
  window.addEventListener('resize', close);
  window.addEventListener('scroll', reposition, true);
  focus(buttons.find((b) => !b.disabled));
  return { close };
}

/**
 * A button that opens a menu. `items` may be a function (evaluated on open).
 * @returns {HTMLButtonElement}
 */
export function menuButton({ label, icon: iconName, items, class: cls, text }) {
  const btn = h('button', {
    type: 'button',
    class: [iconName && !text && 'icon-button', cls],
    'aria-haspopup': 'menu',
    'aria-expanded': 'false',
    'aria-label': text ? undefined : label,
    title: text ? undefined : label,
    on: {
      click: (e) => {
        e.stopPropagation();
        if (btn.getAttribute('aria-expanded') === 'true') {
          closeMenu();
          return;
        }
        openMenu(btn, typeof items === 'function' ? items() : items);
      },
    },
  }, iconName ? icon(iconName) : null, text ? label : null);
  return btn;
}
