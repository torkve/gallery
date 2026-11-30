// Placeholder for views another package implements. The route's meta says which:
//   route('/events', () => import('./views/placeholder.js'), { title: 'nav.events', nav: 'events', owner: '8c' })
// The owning package replaces the loader with its own module (one-line change).

import { h } from '../core/dom.js';
import { t } from '../core/i18n.js';

export default function PlaceholderView(ctx) {
  const { title, owner } = ctx.route.meta;
  return h('section', { class: 'view placeholder-view', dataset: { placeholder: owner ?? '' } },
    h('div', { class: 'view-header' }, h('h1', null, title ? t(title) : ctx.path)),
    h('div', { class: 'card' },
      h('p', null, t('placeholder.body')),
      owner ? h('p', { class: 'muted small' }, t('placeholder.owner', { pkg: owner })) : null));
}
