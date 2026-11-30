// /admin/audit — the audit log, newest first, filterable by action and user.

import { createPager } from '../../core/api.js';
import { h, replace } from '../../core/dom.js';
import { formatDateTime } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { bindForm, field, submitButton, withBusy } from '../../core/ui/form.js';
import { dataTable, loadMoreButton } from '../../core/ui/table.js';
import { toastError } from '../../core/ui/toast.js';
import { adminHeader } from './common.js';

const ACTIONS = ['login', 'login_failed', 'logout', 'passkey_added', 'device_paired', 'device_revoked', 'role_changed', 'user_created', 'media_removed', 'trash_purged'];

export default async function AuditView(ctx) {
  const list = h('div');

  async function load(c) {
    const action = c.query.get('action') ?? '';
    const user = c.query.get('user') ?? '';
    const pager = createPager(c.api, '/admin/audit', { query: { limit: 100, action: action || undefined, user: user || undefined } });
    const table = dataTable({
      caption: t('admin.audit.title'),
      empty: t('admin.audit.empty'),
      columns: [
        { label: t('admin.audit.at'), render: (e) => h('span', { class: 'nowrap' }, formatDateTime(e.at, { timeStyle: 'medium' })) },
        { label: t('admin.audit.action'), render: (e) => h('span', { class: ['badge', !e.success && 'badge-danger'] }, e.action) },
        { label: t('admin.audit.actor'), render: (e) => [e.user_id ? h('a', { href: `/admin/audit?user=${e.user_id}` }, `user:${e.user_id}`) : '—', e.device_id ? ` device:${e.device_id}` : ''] },
        { label: t('admin.audit.target'), render: (e) => h('span', { class: 'mono break' }, e.target ?? '—') },
        { label: t('admin.audit.ip'), render: (e) => h('span', { class: 'mono' }, e.ip ?? '—') },
        {
          label: t('admin.audit.details'),
          render: (e) => (e.details ? h('details', null, h('summary', null, t('admin.audit.show')), h('pre', { class: 'json' }, JSON.stringify(e.details, null, 2))) : '—'),
        },
      ],
    });
    const more = loadMoreButton({
      label: t('common.loadMore'),
      onClick: (button) => withBusy(button, async () => {
        try {
          table.appendRows(await pager.more());
          more.setVisible(!pager.done);
        } catch (e) {
          toastError(e);
        }
      }),
    });
    table.setRows(await pager.more());
    more.setVisible(!pager.done);
    replace(list, table.el, more.el);
    actionField.input.value = action;
    userField.input.value = user;
  }

  const actionField = field({ label: t('admin.audit.action'), name: 'action', attrs: { list: 'audit-actions', autocomplete: 'off', spellcheck: 'false' } });
  const userField = field({ label: t('admin.audit.userId'), name: 'user', type: 'number', attrs: { min: '1', step: '1' } });
  const form = h('form', { class: 'row filters' },
    actionField.el, userField.el,
    h('datalist', { id: 'audit-actions' }, ACTIONS.map((a) => h('option', { value: a }))),
    submitButton(t('common.filter'), { primary: false }));
  bindForm(form, async (v) => {
    const q = new URLSearchParams();
    if (v.action.trim()) q.set('action', v.action.trim());
    if (v.user) q.set('user', v.user);
    const qs = q.toString();
    await ctx.navigate(`/admin/audit${qs ? `?${qs}` : ''}`);
  });

  await load(ctx);
  return {
    el: h('section', { class: 'view view-admin' }, adminHeader(ctx), form, list),
    update: async (c) => {
      await load(c);
      return true;
    },
  };
}
