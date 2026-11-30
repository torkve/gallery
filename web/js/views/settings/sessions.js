// /settings/sessions — browser sessions of this account; revoke any of them.

import { createPager } from '../../core/api.js';
import { h } from '../../core/dom.js';
import { formatDateTime, formatRelative } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { logout } from '../../core/session.js';
import { confirmDialog } from '../../core/ui/dialog.js';
import { withBusy } from '../../core/ui/form.js';
import { dataTable, loadMoreButton } from '../../core/ui/table.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { card, settingsHeader } from './common.js';

/** A short "Firefox on Linux" summary of a User-Agent string (full string in the title). */
export function describeUserAgent(ua) {
  if (!ua) return t('settings.sessions.unknownClient');
  const browser =
    (/Edg\//.test(ua) && 'Edge') ||
    (/OPR\//.test(ua) && 'Opera') ||
    (/Firefox\//.test(ua) && 'Firefox') ||
    (/Chrome\//.test(ua) && 'Chrome') ||
    (/Safari\//.test(ua) && 'Safari') ||
    null;
  const os =
    (/Android/.test(ua) && 'Android') ||
    (/iPhone|iPad|iOS/.test(ua) && 'iOS') ||
    (/Mac OS X|Macintosh/.test(ua) && 'macOS') ||
    (/Windows/.test(ua) && 'Windows') ||
    (/Linux|X11/.test(ua) && 'Linux') ||
    null;
  if (browser && os) return t('settings.sessions.browserOn', { browser, os });
  return browser ?? os ?? ua.slice(0, 40);
}

export default async function SessionsView(ctx) {
  const pager = createPager(ctx.api, '/account/sessions', { query: { limit: 50 } });
  const table = dataTable({
    caption: t('settings.sessions.title'),
    empty: t('settings.sessions.empty'),
    rowKey: (s) => s.id,
    columns: [
      {
        label: t('settings.sessions.client'),
        render: (s) => [
          h('span', { title: s.user_agent ?? '' }, describeUserAgent(s.user_agent)),
          s.current ? [' ', h('span', { class: 'badge badge-accent' }, t('settings.sessions.current'))] : null,
        ],
      },
      { label: t('settings.sessions.ip'), render: (s) => h('span', { class: 'mono' }, s.ip ?? '—') },
      { label: t('settings.sessions.signedIn'), render: (s) => formatDateTime(s.created_at) },
      { label: t('settings.sessions.lastSeen'), render: (s) => formatRelative(s.last_seen_at) },
      {
        label: '',
        srLabel: t('common.actions'),
        actions: true,
        render: (s) => {
          const b = h('button', { type: 'button', class: 'danger', 'aria-label': `${s.current ? t('settings.sessions.signOut') : t('settings.sessions.revoke')}: ${describeUserAgent(s.user_agent)}` }, s.current ? t('settings.sessions.signOut') : t('settings.sessions.revoke'));
          b.addEventListener('click', async () => {
            const ok = await confirmDialog({
              title: s.current ? t('settings.sessions.signOut') : t('settings.sessions.revoke'),
              message: s.current ? t('settings.sessions.signOutConfirm') : t('settings.sessions.revokeConfirm'),
              confirm: s.current ? t('settings.sessions.signOut') : t('settings.sessions.revoke'),
              danger: true,
            });
            if (!ok) return;
            if (s.current) {
              await logout().catch(toastError);
              return;
            }
            await withBusy(b, async () => {
              try {
                await ctx.api.del(`/account/sessions/${s.id}`);
                table.removeRow(s.id);
                toast(t('settings.sessions.revoked'), { type: 'success' });
              } catch (err) {
                toastError(err);
              }
            });
          });
          return b;
        },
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

  return h('section', { class: 'view view-settings' },
    settingsHeader(ctx),
    card(t('settings.sessions.title'), null, h('p', { class: 'muted' }, t('settings.sessions.explain')), table.el, more.el));
}
