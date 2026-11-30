// /admin/users — list, invite (create + invitation token), role, disable, delete.

import { createPager } from '../../core/api.js';
import { h, copyText } from '../../core/dom.js';
import { formatDate, formatDateTime } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { session } from '../../core/session.js';
import { confirmDialog, openDialog } from '../../core/ui/dialog.js';
import { bindForm, field, formError, submitButton, withBusy } from '../../core/ui/form.js';
import { menuButton } from '../../core/ui/menu.js';
import { dataTable, loadMoreButton } from '../../core/ui/table.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { adminHeader } from './common.js';

const ROLES = ['viewer', 'editor', 'admin'];

function roleOptions() {
  return ROLES.map((r) => ({ value: r, label: t(`role.${r}`) }));
}

function statusBadges(u) {
  const out = [];
  if (u.disabled) out.push(h('span', { class: 'badge badge-danger' }, t('admin.users.disabled')));
  if (!u.enrolled) out.push(h('span', { class: 'badge badge-warning' }, t('admin.users.invited')));
  if (!out.length) out.push(h('span', { class: 'badge badge-success' }, t('admin.users.active')));
  return out;
}

function credentials(u) {
  const parts = [];
  if (u.passkey_count) parts.push(t('admin.users.passkeys', { count: u.passkey_count }));
  if (u.has_password) parts.push(u.totp_enabled ? t('admin.users.passwordTotp') : t('admin.users.password'));
  return parts.length ? parts.join(', ') : '—';
}

/** Shows a new invitation token once. */
function invitationDialog(resp) {
  const token = resp.invitation_token;
  return openDialog({
    title: t('admin.users.invitationTitle'),
    content: h('div', { class: 'stack' },
      h('p', null, t('admin.users.invitationExplain', { user: resp.user.user.username })),
      h('p', null, h('code', { class: 'secret', dataset: { testid: 'invitation-token' } }, token)),
      h('p', { class: 'muted small' }, t('admin.users.invitationExpires', { date: formatDateTime(resp.expires) })),
      h('p', { class: 'muted small' }, t('admin.users.invitationWhere', { url: `${location.origin}/invite` })),
      h('div', null, h('button', {
        type: 'button',
        on: { click: async () => toast((await copyText(token)) ? t('common.copied') : t('common.copyFailed')) },
      }, icon('copy'), t('common.copy')))),
    actions: [{ label: t('common.done'), value: true, primary: true }],
    dismissible: false,
  }).result;
}

function inviteDialog(api) {
  const d = openDialog({
    title: t('admin.users.invite'),
    content: (close) => {
      const username = field({ label: t('auth.username'), name: 'username', required: true, autocomplete: 'off', attrs: { autocapitalize: 'none', spellcheck: 'false', maxlength: '64' } });
      const display = field({ label: t('auth.displayName'), name: 'display_name', required: true, autocomplete: 'off', attrs: { maxlength: '100' } });
      const role = field({ label: t('settings.role'), name: 'role', type: 'select', value: 'viewer', options: roleOptions() });
      const form = h('form', { class: 'form', dataset: { form: 'invite-user' } }, username.el, display.el, role.el, formError(),
        h('div', { class: 'form-actions' }, submitButton(t('admin.users.create'))));
      bindForm(form, async (v) => {
        const resp = await api.post('/admin/users', { username: v.username.trim(), display_name: v.display_name.trim(), role: v.role });
        close(resp);
      });
      return form;
    },
  });
  return d.result;
}

export default async function UsersView(ctx) {
  const { api } = ctx;
  const me = session.get().user;
  const pager = createPager(api, '/admin/users', { query: { limit: 100 } });

  async function update(u, patch, message) {
    try {
      const updated = await api.patch(`/admin/users/${u.user.id}`, patch);
      table.updateRow(updated);
      toast(message, { type: 'success' });
    } catch (e) {
      toastError(e);
    }
  }

  const table = dataTable({
    caption: t('admin.users.title'),
    empty: t('admin.users.empty'),
    rowKey: (u) => u.user.id,
    columns: [
      {
        label: t('admin.users.user'),
        render: (u) => [h('strong', null, u.user.display_name), h('br'), h('span', { class: 'mono muted small' }, u.user.username), u.user.id === me?.id ? [' ', h('span', { class: 'badge badge-accent' }, t('admin.users.you'))] : null],
      },
      { label: t('settings.role'), render: (u) => t(`role.${u.user.role}`) },
      { label: t('admin.users.status'), render: (u) => statusBadges(u) },
      { label: t('admin.users.credentials'), render: (u) => credentials(u) },
      { label: t('admin.users.devices'), num: true, render: (u) => String(u.device_count) },
      { label: t('common.created'), render: (u) => formatDate(u.created_at) },
      {
        label: '',
        srLabel: t('common.actions'),
        actions: true,
        render: (u) => menuButton({
          label: t('admin.users.actionsFor', { user: u.user.username }),
          icon: 'more',
          items: () => [
            { heading: t('admin.users.changeRole') },
            ...ROLES.filter((r) => r !== u.user.role).map((r) => ({
              label: t('admin.users.makeRole', { role: t(`role.${r}`) }),
              run: async () => {
                const ok = await confirmDialog({ title: t('admin.users.changeRole'), message: t('admin.users.roleConfirm', { user: u.user.username, role: t(`role.${r}`) }), confirm: t('common.ok') });
                if (ok) await update(u, { role: r }, t('admin.users.roleChanged'));
              },
            })),
            { separator: true },
            u.disabled
              ? { label: t('admin.users.enable'), run: () => update(u, { disabled: false }, t('admin.users.enabled')) }
              : {
                  label: t('admin.users.disable'),
                  danger: true,
                  run: async () => {
                    const ok = await confirmDialog({ title: t('admin.users.disable'), message: t('admin.users.disableConfirm', { user: u.user.username }), confirm: t('admin.users.disable'), danger: true });
                    if (ok) await update(u, { disabled: true }, t('admin.users.disabledToast'));
                  },
                },
            {
              label: t('common.delete'),
              danger: true,
              disabled: u.user.id === me?.id,
              run: async () => {
                const ok = await confirmDialog({ title: t('admin.users.deleteTitle'), message: t('admin.users.deleteConfirm', { user: u.user.username }), confirm: t('common.delete'), danger: true });
                if (!ok) return;
                try {
                  await api.del(`/admin/users/${u.user.id}`);
                  table.removeRow(u.user.id);
                  toast(t('admin.users.deleted'), { type: 'success' });
                } catch (e) {
                  toastError(e);
                }
              },
            },
          ],
        }),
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

  const invite = h('button', { type: 'button', class: 'primary', dataset: { action: 'invite-user' } }, icon('plus'), t('admin.users.invite'));
  invite.addEventListener('click', async () => {
    const resp = await inviteDialog(api);
    if (!resp) return;
    await invitationDialog(resp);
    pager.reset();
    try {
      table.setRows(await pager.more());
      more.setVisible(!pager.done);
    } catch (e) {
      toastError(e);
    }
  });

  return h('section', { class: 'view view-admin' },
    adminHeader(ctx),
    h('div', { class: 'row-between' }, h('p', { class: 'muted' }, t('admin.users.explain')), invite),
    table.el,
    more.el);
}
