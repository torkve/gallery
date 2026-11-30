// Shared parts of the Admin pages.

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { tabs } from '../../core/ui/tabs.js';

export function adminHeader(ctx) {
  return [
    h('div', { class: 'view-header' }, h('h1', null, t('admin.title'))),
    tabs([
      { href: '/admin/users', label: t('admin.tab.users'), match: (p) => p === '/admin' || p === '/admin/users' },
      { href: '/admin/jobs', label: t('admin.tab.jobs') },
      { href: '/admin/audit', label: t('admin.tab.audit') },
      { href: '/admin/status', label: t('admin.tab.status') },
      { href: '/admin/import', label: t('admin.tab.import') },
    ], ctx.path, { label: t('admin.title') }),
  ];
}
