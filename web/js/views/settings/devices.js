// /settings/devices — paired phones: list, revoke, pair a new one (QR code).
// Pairing (docs/PROTOCOL.md §3): POST /account/devices/pairing (recent re-auth)
// returns a one-time code, valid 5 minutes, and its QR as SVG; the app scans it.

import { createPager } from '../../core/api.js';
import { Scope } from '../../core/component.js';
import { h, replace } from '../../core/dom.js';
import { formatClock, formatDateTime, formatRelative } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { confirmDialog, openDialog } from '../../core/ui/dialog.js';
import { field, withBusy } from '../../core/ui/form.js';
import { svgImage } from '../../core/ui/svg-image.js';
import { dataTable, loadMoreButton } from '../../core/ui/table.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { card, settingsHeader } from './common.js';

const PLATFORM = { android: 'Android', ios: 'iOS' };

/** "M3T7 Q2KX W9ZB …" for manual entry (the apps strip spaces). */
export function groupCode(code) {
  return String(code).replace(/(.{4})(?=.)/g, '$1 ');
}

async function allDeviceIds(api) {
  const ids = new Set();
  for await (const items of api.pages('/account/devices', { query: { limit: 100 } })) {
    for (const d of items) ids.add(d.id);
  }
  return ids;
}

/**
 * The pairing dialog: scope choice → QR + code + countdown. Resolves true when a
 * new device appeared while it was open.
 */
export function pairingDialog(api) {
  const s = new Scope();
  const client = api.with(s.signal);
  const body = h('div', { class: 'stack' });
  let known = null;
  let paired = false;

  const d = openDialog({
    title: t('settings.devices.pairTitle'),
    wide: false,
    content: () => ({ el: body, destroy: () => s.dispose() }),
  });

  function showStart() {
    const lib = field({ label: t('settings.devices.libraryScope'), name: 'library', type: 'checkbox', hint: t('settings.devices.libraryScopeHint') });
    const button = h('button', { type: 'button', class: 'primary', dataset: { action: 'create-pairing' } }, t('settings.devices.showCode'));
    button.addEventListener('click', () =>
      withBusy(button, async () => {
        try {
          if (!known) known = await allDeviceIds(client);
          const req = lib.input.checked ? { scopes: ['upload', 'sync', 'library'] } : {};
          // Raw response: its Date header lets the countdown ignore client clock skew.
          const res = await client.post('/account/devices/pairing', req, { raw: true });
          const p = await res.json();
          const serverNow = Date.parse(res.headers.get('date') ?? '');
          const ttl = Number.isNaN(serverNow) ? Date.parse(p.expires) - Date.now() : Date.parse(p.expires) - serverNow;
          showCode(p, Date.now() + Math.min(ttl, 5 * 60 * 1000));
        } catch (e) {
          toastError(e);
        }
      }),
    );
    replace(body, h('p', null, t('settings.devices.pairExplain')), lib.el, h('div', { class: 'form-actions' }, button));
  }

  /** @param {object} p pairing response  @param {number} expires local-clock deadline (ms) */
  function showCode(p, expires) {
    const step = s.child();
    const qr = step.own(svgImage(p.qr_svg, { alt: t('settings.devices.qrAlt'), class: 'qr' }));
    const clock = h('span', { class: 'countdown', dataset: { testid: 'pairing-countdown' } });
    const status = h('p', { class: 'muted', role: 'status' });
    const again = h('button', { type: 'button', hidden: true }, icon('refresh'), t('settings.devices.newCode'));
    again.addEventListener('click', () => {
      step.dispose();
      showStart();
    });
    const tick = () => {
      const left = Math.round((expires - Date.now()) / 1000);
      if (left <= 0) {
        clock.textContent = t('settings.devices.expired');
        clock.classList.add('expired');
        qr.el.hidden = true;
        again.hidden = false;
        return false;
      }
      clock.textContent = formatClock(left);
      return true;
    };
    tick();
    const timer = step.interval(() => {
      if (!tick()) clearInterval(timer);
    }, 1000);
    // Watch for the new device so the dialog can close by itself.
    let polling = false;
    step.interval(async () => {
      if (paired || polling || Date.now() > expires) return;
      polling = true;
      try {
        const ids = await allDeviceIds(client);
        if ([...ids].some((id) => !known.has(id))) {
          paired = true;
          d.close(true);
        }
      } catch {
        // Polling is best-effort.
      } finally {
        polling = false;
      }
    }, 3000);
    replace(body,
      h('p', null, t('settings.devices.scan')),
      qr.el,
      h('dl', { class: 'kv' },
        h('dt', null, t('settings.devices.server')), h('dd', { class: 'mono' }, p.server_url),
        h('dt', null, t('settings.devices.code')), h('dd', { class: 'mono secret', dataset: { testid: 'pairing-code' } }, groupCode(p.code)),
        h('dt', null, t('settings.devices.expiresIn')), h('dd', null, clock)),
      status,
      h('div', { class: 'form-actions' }, again));
  }

  showStart();
  return d.result.then((v) => v === true);
}

export default async function DevicesView(ctx) {
  const pager = createPager(ctx.api, '/account/devices', { query: { limit: 50 } });
  const table = dataTable({
    caption: t('settings.devices.title'),
    empty: t('settings.devices.empty'),
    rowKey: (d) => d.id,
    columns: [
      { label: t('common.name'), render: (d) => [d.name, d.attested ? [' ', h('span', { class: 'badge badge-success', title: t('settings.devices.attestedHint') }, t('settings.devices.attested'))] : null] },
      { label: t('settings.devices.platform'), render: (d) => PLATFORM[d.platform] ?? d.platform },
      { label: t('settings.devices.scopes'), render: (d) => (d.scopes ?? []).map((sc) => [h('span', { class: 'badge' }, t(`scope.${sc}`)), ' ']) },
      { label: t('settings.devices.paired'), render: (d) => formatDateTime(d.created_at) },
      { label: t('settings.sessions.lastSeen'), render: (d) => (d.last_seen_at ? formatRelative(d.last_seen_at) : t('common.never')) },
      {
        label: '',
        srLabel: t('common.actions'),
        actions: true,
        render: (d) => {
          const b = h('button', { type: 'button', class: 'danger', 'aria-label': `${t('settings.devices.revoke')}: ${d.name}` }, t('settings.devices.revoke'));
          b.addEventListener('click', async () => {
            const ok = await confirmDialog({ title: t('settings.devices.revoke'), message: t('settings.devices.revokeConfirm', { name: d.name }), confirm: t('settings.devices.revoke'), danger: true });
            if (!ok) return;
            await withBusy(b, async () => {
              try {
                await ctx.api.del(`/account/devices/${d.id}`);
                table.removeRow(d.id);
                toast(t('settings.devices.revoked'), { type: 'success' });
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

  const reload = async () => {
    pager.reset();
    table.setRows(await pager.more());
    more.setVisible(!pager.done);
  };
  await reload();

  const pair = h('button', { type: 'button', class: 'primary', dataset: { action: 'pair-device' } }, icon('phone'), t('settings.devices.pair'));
  pair.addEventListener('click', async () => {
    const done = await pairingDialog(ctx.api);
    if (done) toast(t('settings.devices.pairedToast'), { type: 'success' });
    reload().catch(toastError);
  });

  return h('section', { class: 'view view-settings' },
    settingsHeader(ctx),
    card(t('settings.devices.title'), pair,
      h('p', { class: 'muted', dataset: { testid: 'devices-explain' } }, t('settings.devices.explain')),
      h('details', { class: 'device-scopes' },
        h('summary', null, t('settings.devices.scopesTitle')),
        h('dl', { class: 'kv', dataset: { testid: 'device-scopes' } }, ['upload', 'sync', 'people', 'library'].flatMap((sc) => [
          h('dt', null, h('span', { class: 'badge' }, t(`scope.${sc}`))),
          h('dd', null, t(`settings.devices.scope.${sc}`)),
        ]))),
      table.el, more.el));
}
