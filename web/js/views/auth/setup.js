// /setup (first run, one-time setup token from the server log) and /invite
// (invitation token from an admin). Both use POST /auth/setup/begin + /auth/setup;
// the server tells the two apart by the token. The new account enrols either a
// passkey or a password plus an authenticator app (TOTP).

import { h, replace } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { session, setUser } from '../../core/session.js';
import { bindForm, field, formError, requireMatch, submitButton } from '../../core/ui/form.js';
import { svgImage } from '../../core/ui/svg-image.js';
import { createCredential, webauthnAvailable } from '../../core/webauthn.js';
import { authPost, SecondFactor } from './flows.js';

export default function SetupView(ctx) {
  const firstRun = ctx.route.meta.mode === 'setup';
  const s = ctx.scope;
  const body = h('div', { class: 'stack' });
  let child = null;
  const setChild = (inst) => {
    child?.destroy?.();
    child = inst;
  };
  s.add(() => child?.destroy?.());

  const finish = (result) => {
    if (result?.status === 'logged_in') {
      setUser(result.user, { setupRequired: false });
      ctx.navigate('/settings/security?welcome=1', { replace: true });
    } else if (result?.status === 'second_factor_required') {
      setChild(SecondFactor({ result, onResult: finish, onBack: () => showStart() }));
      replace(body, child.el);
    }
  };

  function showStart() {
    setChild(null);
    const token = field({
      label: firstRun ? t('auth.setup.token') : t('auth.invite.token'),
      name: 'setup_token',
      required: true,
      autocomplete: 'off',
      hint: firstRun ? t('auth.setup.tokenHint') : t('auth.invite.tokenHint'),
      attrs: { autocapitalize: 'characters', spellcheck: 'false', class: 'mono' },
    });
    const username = firstRun
      ? field({ label: t('auth.username'), name: 'username', required: true, autocomplete: 'username', hint: t('auth.setup.usernameHint'), attrs: { autocapitalize: 'none', spellcheck: 'false', maxlength: '64' } })
      : null;
    const display = field({ label: t('auth.displayName'), name: 'display_name', required: true, autocomplete: 'name', attrs: { maxlength: '100' } });
    const canPasskey = webauthnAvailable();
    const choice = (value, title, desc, checked, disabled) =>
      h('label', { class: 'choice' },
        h('input', { type: 'radio', name: 'method', value, checked, disabled, required: true }),
        h('span', null, h('strong', null, title), h('span', { class: 'muted small' }, desc)));
    const method = h('fieldset', null,
      h('legend', null, t('auth.setup.method')),
      h('div', { class: 'choice-list' },
        choice('passkey', t('auth.setup.methodPasskey'), canPasskey ? t('auth.setup.methodPasskeyDesc') : t('auth.login.noWebauthn'), canPasskey, !canPasskey),
        choice('password', t('auth.setup.methodPassword'), t('auth.setup.methodPasswordDesc'), !canPasskey, false)));
    const form = h('form', { class: 'form', dataset: { form: 'setup-begin' } },
      token.el, username?.el, display.el, method, formError(),
      h('div', { class: 'form-actions' }, submitButton(t('auth.setup.continue'))));
    bindForm(form, async (v) => {
      const setupToken = v.setup_token.trim();
      const begin = await authPost('/auth/setup/begin', {
        setup_token: setupToken,
        username: firstRun ? v.username.trim() : '',
        display_name: v.display_name.trim(),
        method: v.method,
      }, s.signal);
      if (v.method === 'passkey') {
        const credential = await createCredential(begin.passkey, { signal: s.signal });
        finish(await authPost('/auth/setup', { setup_token: setupToken, ceremony_id: begin.ceremony_id, proof: { method: 'passkey', credential } }, s.signal));
      } else {
        showTotp(setupToken, begin);
      }
    });
    replace(body, form);
  }

  function showTotp(setupToken, begin) {
    const qr = svgImage(begin.totp.qr_svg, { alt: t('settings.totp.qrAlt'), class: 'qr' });
    setChild(qr);
    const pass = field({ label: t('auth.setup.newPassword'), name: 'password', type: 'password', required: true, autocomplete: 'new-password', hint: t('auth.passwordRules'), attrs: { minlength: '12' } });
    const confirm = field({ label: t('auth.setup.confirmPassword'), name: 'confirm', type: 'password', required: true, autocomplete: 'new-password', attrs: { minlength: '12' } });
    const code = field({ label: t('auth.secondFactor.totpLabel'), name: 'totp_code', hint: t('auth.setup.totpHint'), autocomplete: 'one-time-code', attrs: { inputmode: 'numeric', pattern: '[0-9 ]{6,8}', maxlength: '8', class: 'code-input' } });
    requireMatch(pass.input, confirm.input, t('auth.passwordMismatch'));
    const form = h('form', { class: 'form', dataset: { form: 'setup-password' } },
      h('p', null, t('settings.totp.scan')),
      qr.el,
      h('p', { class: 'small' }, t('settings.totp.manual'), ' ', h('code', { class: 'secret' }, begin.totp.secret)),
      h('p', { class: 'small' }, h('a', { href: begin.totp.otpauth_uri, 'data-native': '' }, t('settings.totp.openApp'))),
      pass.el, confirm.el, code.el, formError(),
      h('div', { class: 'form-actions' },
        submitButton(t('auth.setup.finish')),
        h('button', { type: 'button', on: { click: () => showStart() } }, t('auth.back'))));
    bindForm(form, async (v) => {
      finish(await authPost('/auth/setup', {
        setup_token: setupToken,
        ceremony_id: begin.ceremony_id,
        proof: { method: 'password', password: v.password, totp_code: (v.totp_code || '').replace(/\s/g, '') },
      }, s.signal));
    });
    replace(body, form);
  }

  showStart();
  const intro = firstRun ? t('auth.setup.intro') : t('auth.invite.intro');
  return h('section', { class: 'auth-card view-setup' },
    h('div', { class: 'brand' }, icon('logo'), t('app.name')),
    h('h1', null, firstRun ? t('auth.setup.title') : t('auth.invite.title')),
    h('p', { class: 'muted' }, intro),
    body,
    !firstRun && !session.get().user ? h('p', { class: 'muted small' }, h('a', { href: '/login' }, t('auth.invite.haveAccount'))) : null,
  );
}
