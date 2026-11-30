// /settings/security — passkeys, authenticator app (TOTP), recovery codes, password.
// Every change here needs a recent re-authentication; the api layer prompts for it
// (reauth_required → dialog → retry), so the code below just calls the routes.

import { h, replace, copyText, downloadFile } from '../../core/dom.js';
import { formatDateTime, formatRelative } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { confirmDialog, openDialog, promptDialog } from '../../core/ui/dialog.js';
import { bindForm, field, formError, requireMatch, submitButton, withBusy } from '../../core/ui/form.js';
import { svgImage } from '../../core/ui/svg-image.js';
import { dataTable } from '../../core/ui/table.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { createCredential, webauthnAvailable } from '../../core/webauthn.js';
import { card, settingsHeader } from './common.js';

/** Shows freshly generated recovery codes once, with copy and download. */
export function showRecoveryCodes(codes) {
  const text = codes.join('\n') + '\n';
  return openDialog({
    title: t('settings.recovery.newTitle'),
    content: h('div', { class: 'stack' },
      h('p', null, t('settings.recovery.saveThem')),
      h('ul', { class: 'codes', dataset: { testid: 'recovery-codes' } }, codes.map((c) => h('li', null, c))),
      h('div', { class: 'row' },
        h('button', {
          type: 'button',
          on: { click: async () => toast((await copyText(text)) ? t('common.copied') : t('common.copyFailed')) },
        }, icon('copy'), t('common.copy')),
        h('button', { type: 'button', on: { click: () => downloadFile('gallery-recovery-codes.txt', text) } }, icon('download'), t('common.download')))),
    actions: [{ label: t('settings.recovery.saved'), value: true, primary: true }],
    dismissible: false,
  }).result;
}

export default async function SecurityView(ctx) {
  const { api, scope } = ctx;
  const root = h('div', { class: 'stack' });
  const welcome = ctx.query.get('welcome') === '1';

  async function load() {
    const allPasskeys = async () => {
      const out = [];
      for await (const items of api.pages('/account/passkeys', { query: { limit: 100 } })) out.push(...items);
      return out;
    };
    const [account, passkeys] = await Promise.all([api.get('/account'), allPasskeys()]);
    replace(root,
      welcome ? h('div', { class: 'notice notice-success' }, t('settings.welcome')) : null,
      passkeysCard(account, passkeys),
      totpCard(account),
      recoveryCard(account),
      passwordCard(account));
  }

  const refresh = () => load().catch(toastError);

  // ----- passkeys -----
  function passkeysCard(account, items) {
    const table = dataTable({
      caption: t('settings.passkeys.title'),
      empty: t('settings.passkeys.empty'),
      columns: [
        { label: t('common.name'), render: (p) => [p.name, p.backed_up ? [' ', h('span', { class: 'badge', title: t('settings.passkeys.syncedHint') }, t('settings.passkeys.synced'))] : null] },
        { label: t('common.created'), render: (p) => formatDateTime(p.created_at) },
        { label: t('settings.passkeys.lastUsed'), render: (p) => (p.last_used_at ? formatRelative(p.last_used_at) : t('common.never')) },
        {
          label: '',
          srLabel: t('common.actions'),
          actions: true,
          render: (p) => h('button', {
            type: 'button',
            class: 'danger',
            'aria-label': t('common.removeItem', { name: p.name }),
            on: {
              click: async (e) => {
                const btn = e.currentTarget;
                const ok = await confirmDialog({ title: t('settings.passkeys.removeTitle'), message: t('settings.passkeys.removeConfirm', { name: p.name }), confirm: t('common.remove'), danger: true });
                if (!ok) return;
                await withBusy(btn, async () => {
                  try {
                    await api.del(`/account/passkeys/${p.id}`);
                    toast(t('settings.passkeys.removed'), { type: 'success' });
                    await refresh();
                  } catch (err) {
                    toastError(err);
                  }
                });
              },
            },
          }, t('common.remove')),
        },
      ],
    });
    table.setRows(items);
    const add = h('button', { type: 'button', class: 'primary', disabled: !webauthnAvailable(), dataset: { action: 'add-passkey' } }, icon('plus'), t('settings.passkeys.add'));
    add.addEventListener('click', async () => {
      const name = await promptDialog({ title: t('settings.passkeys.add'), label: t('settings.passkeys.nameLabel'), hint: t('settings.passkeys.nameHint'), value: '', maxLength: 64 });
      if (!name) return;
      await withBusy(add, async () => {
        try {
          const begin = await api.post('/account/passkeys/begin', { name });
          const credential = await createCredential(begin.options, { signal: ctx.signal });
          await api.post('/account/passkeys', { ceremony_id: begin.ceremony_id, credential });
          toast(t('settings.passkeys.added'), { type: 'success' });
          await refresh();
        } catch (err) {
          toastError(err);
        }
      });
    });
    return card(t('settings.passkeys.title'), add,
      h('p', { class: 'muted' }, t('settings.passkeys.explain')),
      webauthnAvailable() ? null : h('p', { class: 'notice notice-warning' }, t('auth.login.noWebauthn')),
      table.el);
  }

  // ----- TOTP -----
  function totpCard(account) {
    const status = account.totp_enabled
      ? h('span', { class: 'badge badge-success' }, t('common.enabled'))
      : h('span', { class: 'badge' }, t('common.disabled'));
    let action;
    if (account.totp_enabled) {
      action = h('button', { type: 'button', class: 'danger' }, t('settings.totp.disable'));
      action.addEventListener('click', async () => {
        const ok = await confirmDialog({ title: t('settings.totp.disable'), message: t('settings.totp.disableConfirm'), confirm: t('settings.totp.disable'), danger: true });
        if (!ok) return;
        await withBusy(action, async () => {
          try {
            await api.del('/account/totp');
            toast(t('settings.totp.disabled'), { type: 'success' });
            await refresh();
          } catch (err) {
            toastError(err);
          }
        });
      });
    } else {
      action = h('button', { type: 'button', class: 'primary', dataset: { action: 'enable-totp' } }, t('settings.totp.enable'));
      action.addEventListener('click', () =>
        withBusy(action, async () => {
          try {
            const begin = await api.post('/account/totp/begin', {});
            if (await totpEnrolDialog(begin)) {
              toast(t('settings.totp.enabled'), { type: 'success' });
              await refresh();
            }
          } catch (err) {
            toastError(err);
          }
        }),
      );
    }
    return card(t('settings.totp.title'), action, h('p', null, status, ' ', h('span', { class: 'muted' }, t('settings.totp.explain'))));
  }

  function totpEnrolDialog(begin) {
    let qr = null;
    const d = openDialog({
      title: t('settings.totp.enable'),
      content: (close) => {
        qr = svgImage(begin.totp.qr_svg, { alt: t('settings.totp.qrAlt'), class: 'qr' });
        const code = field({ label: t('auth.secondFactor.totpLabel'), name: 'code', required: true, autocomplete: 'one-time-code', attrs: { inputmode: 'numeric', pattern: '[0-9 ]{6,8}', maxlength: '8', class: 'code-input', autofocus: true } });
        const form = h('form', { class: 'form', dataset: { form: 'totp-confirm' } },
          h('p', null, t('settings.totp.scan')),
          qr.el,
          h('p', { class: 'small' }, t('settings.totp.manual'), ' ', h('code', { class: 'secret', dataset: { testid: 'totp-secret' } }, begin.totp.secret)),
          h('p', { class: 'small' }, h('a', { href: begin.totp.otpauth_uri }, t('settings.totp.openApp'))),
          code.el, formError(),
          h('div', { class: 'form-actions' }, submitButton(t('auth.verify'))));
        bindForm(form, async (v) => {
          await api.post('/account/totp/confirm', { ceremony_id: begin.ceremony_id, code: v.code.replace(/\s/g, '') });
          close(true);
        });
        return { el: form, destroy: () => qr.destroy() };
      },
    });
    return d.result.then((v) => v === true);
  }

  // ----- recovery codes -----
  function recoveryCard(account) {
    const n = account.recovery_codes_remaining;
    const button = h('button', { type: 'button', dataset: { action: 'recovery-codes' } }, icon('refresh'), n > 0 ? t('settings.recovery.regenerate') : t('settings.recovery.generate'));
    button.addEventListener('click', async () => {
      if (n > 0) {
        const ok = await confirmDialog({ title: t('settings.recovery.regenerate'), message: t('settings.recovery.regenerateConfirm'), confirm: t('settings.recovery.regenerate') });
        if (!ok) return;
      }
      await withBusy(button, async () => {
        try {
          const r = await api.post('/account/recovery-codes', {});
          await showRecoveryCodes(r.codes);
          await refresh();
        } catch (err) {
          toastError(err);
        }
      });
    });
    return card(t('settings.recovery.title'), button,
      h('p', null, t('settings.recovery.remaining', { count: n }), ' ', h('span', { class: 'muted' }, t('settings.recovery.explain'))),
      n === 0 ? h('p', { class: 'notice notice-warning' }, t('settings.recovery.none')) : null);
  }

  // ----- password -----
  function passwordCard(account) {
    const pass = field({ label: t('auth.setup.newPassword'), name: 'new_password', type: 'password', required: true, autocomplete: 'new-password', hint: t('auth.passwordRules'), attrs: { minlength: '12' } });
    const confirm = field({ label: t('auth.setup.confirmPassword'), name: 'confirm', type: 'password', required: true, autocomplete: 'new-password', attrs: { minlength: '12' } });
    requireMatch(pass.input, confirm.input, t('auth.passwordMismatch'));
    const form = h('form', { class: 'form', dataset: { form: 'password' } },
      h('input', { type: 'text', name: 'username', autocomplete: 'username', hidden: true, value: account.user.username, disabled: true }),
      pass.el, confirm.el, formError(),
      h('div', { class: 'form-actions' }, submitButton(account.has_password ? t('settings.password.change') : t('settings.password.set'))));
    bindForm(form, async (v) => {
      await api.patch('/account', { new_password: v.new_password });
      form.reset();
      toast(t('settings.password.changed'), { type: 'success' });
      await refresh();
    });
    let remove = null;
    if (account.has_password) {
      remove = h('button', { type: 'button', class: 'danger', disabled: account.passkey_count === 0, title: account.passkey_count === 0 ? t('settings.password.removeNeedsPasskey') : undefined }, t('settings.password.remove'));
      remove.addEventListener('click', async () => {
        const ok = await confirmDialog({ title: t('settings.password.remove'), message: t('settings.password.removeConfirm'), confirm: t('common.remove'), danger: true });
        if (!ok) return;
        await withBusy(remove, async () => {
          try {
            await api.patch('/account', { remove_password: true });
            toast(t('settings.password.removed'), { type: 'success' });
            await refresh();
          } catch (err) {
            toastError(err);
          }
        });
      });
    }
    return card(t('settings.password.title'), remove,
      h('p', { class: 'muted' }, account.has_password ? t('settings.password.explainSet') : t('settings.password.explainUnset')),
      form);
  }

  await load();
  scope.add(() => replace(root));
  return h('section', { class: 'view view-settings' }, settingsHeader(ctx), root);
}
