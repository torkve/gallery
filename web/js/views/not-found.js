// Fallback views: unknown path ("*") and insufficient role (/forbidden).

import { h } from '../core/dom.js';
import { t } from '../core/i18n.js';

export default function NotFoundView(ctx) {
  const forbidden = ctx.route.meta.kind === 'forbidden';
  return h('section', { class: 'view' },
    h('div', { class: 'view-header' }, h('h1', null, forbidden ? t('forbidden.title') : t('notFound.title'))),
    h('div', { class: 'card' },
      h('p', null, forbidden ? t('forbidden.body') : t('notFound.body')),
      h('p', null, h('a', { href: '/' }, t('notFound.home')))));
}
