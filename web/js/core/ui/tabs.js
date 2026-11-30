// Link tabs for multi-page sections (Settings, Admin): each tab is a route.
//
//   tabs([{ href: '/settings', label: t('settings.tab.profile') }, …], ctx.path)

import { h } from '../dom.js';

export function tabs(items, currentPath, { label } = {}) {
  return h('nav', { 'aria-label': label },
    h('ul', { class: 'tabs' }, items.map((it) => {
      const active = it.match ? it.match(currentPath) : currentPath === it.href;
      return h('li', null, h('a', { href: it.href, 'aria-current': active ? 'page' : undefined }, it.label));
    })));
}
