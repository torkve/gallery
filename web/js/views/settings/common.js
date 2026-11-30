// Shared parts of the Settings pages.

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { tabs } from '../../core/ui/tabs.js';

/** The Settings header with its tabs. */
export function settingsHeader(ctx) {
  return [
    h('div', { class: 'view-header' }, h('h1', null, t('settings.title'))),
    tabs([
      { href: '/settings', label: t('settings.tab.profile') },
      { href: '/settings/security', label: t('settings.tab.security') },
      { href: '/settings/sessions', label: t('settings.tab.sessions') },
      { href: '/settings/devices', label: t('settings.tab.devices') },
    ], ctx.path, { label: t('settings.title') }),
  ];
}

/** A card with a header (title + optional actions) and body children. */
export function card(title, actions, ...children) {
  return h('section', { class: 'card' },
    h('div', { class: 'card-header' }, h('h2', null, title), actions ? h('div', { class: 'actions' }, actions) : null),
    ...children);
}
