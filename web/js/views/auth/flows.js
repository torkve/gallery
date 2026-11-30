// Login building blocks shared by /login, /setup, /invite and the re-auth dialog.
//
// LoginPanel walks the server's login state machine (docs/API.md §Authentication):
//   passkey (discoverable)  → POST /auth/passkey/login/begin {} → navigator.credentials.get
//                           → POST /auth/passkey/login/finish → LoginResult
//   password                → POST /auth/password/login → second_factor_required
//     + totp / recovery     → POST /auth/totp/verify {login_ticket, code, method}
//     + passkey             → begin {login_ticket} → get → finish
// LoginResult "logged_in" ends it; "second_factor_required" switches to the
// second-factor step. Auth requests never trigger the global 401 / re-auth handlers.

import { api, ApiError } from '../../core/api.js';
import { Scope } from '../../core/component.js';
import { h, replace, focus } from '../../core/dom.js';
import { errorMessage } from '../../core/errors.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { session, setUser } from '../../core/session.js';
import { openDialog } from '../../core/ui/dialog.js';
import { bindForm, field, formError, setFormError, submitButton, withBusy } from '../../core/ui/form.js';
import { getAssertion, webauthnAvailable } from '../../core/webauthn.js';

const AUTH = { auth: false, reauth: false };

/** POST helper for auth routes (no global handlers). */
export function authPost(path, body, signal) {
  return api.post(path, body, { ...AUTH, signal });
}

/** Normalises a typed code: strips spaces and dashes for TOTP, keeps recovery codes as typed (trimmed, upper case). */
function cleanCode(code, method) {
  const s = String(code).trim();
  return method === 'totp' ? s.replace(/[\s-]/g, '') : s.toUpperCase();
}

/**
 * The second-factor step after a password (or a setup that answered
 * second_factor_required).
 * @param {object} o
 * @param {{second_factor: string[], login_ticket: string, expires: string}} o.result
 * @param {(r: object) => void} o.onResult  receives the next LoginResult
 * @param {() => void} o.onBack
 */
export function SecondFactor({ result, onResult, onBack }) {
  const s = new Scope();
  const factors = result.second_factor ?? [];
  let method = factors.includes('totp') ? 'totp' : factors.includes('recovery_code') ? 'recovery_code' : null;
  const el = h('div', { class: 'stack second-factor' });

  const render = () => {
    const parts = [h('h2', null, t('auth.secondFactor.title'))];

    if (factors.includes('passkey') && webauthnAvailable()) {
      const pkButton = h('button', { type: 'button', class: method ? '' : 'primary block' }, icon('key'), t('auth.secondFactor.usePasskey'));
      const pkError = formError();
      pkButton.addEventListener('click', () =>
        withBusy(pkButton, async () => {
          pkError.hidden = true;
          try {
            const begin = await authPost('/auth/passkey/login/begin', { login_ticket: result.login_ticket }, s.signal);
            const credential = await getAssertion(begin.options, { signal: s.signal });
            onResult(await authPost('/auth/passkey/login/finish', { ceremony_id: begin.ceremony_id, credential }, s.signal));
          } catch (e) {
            if (e?.name === 'AbortError') return;
            if (e instanceof ApiError && e.code === 'ceremony_expired') return onBack(e);
            pkError.textContent = errorMessage(e);
            pkError.hidden = false;
          }
        }),
      );
      parts.push(h('div', { class: 'stack' }, pkButton, pkError));
      if (method) parts.push(h('div', { class: 'auth-divider' }, t('auth.or')));
    }

    if (method) {
      const isTotp = method === 'totp';
      const code = field({
        label: isTotp ? t('auth.secondFactor.totpLabel') : t('auth.secondFactor.recoveryLabel'),
        name: 'code',
        required: true,
        autocomplete: 'one-time-code',
        hint: isTotp ? t('auth.secondFactor.totpHint') : t('auth.secondFactor.recoveryHint'),
        attrs: isTotp
          ? { inputmode: 'numeric', pattern: '[0-9 ]{6,8}', maxlength: '8', class: 'code-input', autofocus: true }
          : { autocapitalize: 'characters', spellcheck: 'false', class: 'code-input', autofocus: true },
      });
      const form = h('form', { class: 'form' }, code.el, formError(), h('div', { class: 'form-actions' }, submitButton(t('auth.verify'))));
      bindForm(form, async (v) => {
        try {
          onResult(await authPost('/auth/totp/verify', { login_ticket: result.login_ticket, code: cleanCode(v.code, method), method }, s.signal));
        } catch (e) {
          if (e instanceof ApiError && e.code === 'ceremony_expired') return onBack(e);
          code.input.select();
          throw e;
        }
      });
      parts.push(form);
      const other = method === 'totp' && factors.includes('recovery_code') ? 'recovery_code' : method === 'recovery_code' && factors.includes('totp') ? 'totp' : null;
      if (other) {
        parts.push(h('p', null, h('button', {
          type: 'button',
          class: 'link-button',
          on: { click: () => { method = other; render(); } },
        }, other === 'totp' ? t('auth.secondFactor.useTotp') : t('auth.secondFactor.useRecovery'))));
      }
    }
    parts.push(h('p', null, h('button', { type: 'button', class: 'link-button', on: { click: () => onBack(null) } }, t('auth.back'))));
    replace(el, parts);
    const first = el.querySelector('[autofocus]') ?? el.querySelector('button');
    if (first) focus(first);
  };
  render();
  return s.component(el);
}

/**
 * The complete login UI.
 * @param {object} o
 * @param {(user: object) => void} o.onLoggedIn
 * @param {string} [o.username]  prefilled (re-auth)
 * @param {boolean} [o.lockUsername]  read-only username (re-auth)
 */
export function LoginPanel({ onLoggedIn, username = '', lockUsername = false }) {
  const s = new Scope();
  const el = h('div', { class: 'login-panel' });
  const methods = session.get().methods ?? ['passkey', 'password'];
  let step = null;
  let notice = null;

  const handleResult = (r) => {
    if (r?.status === 'logged_in') {
      onLoggedIn(r.user);
    } else if (r?.status === 'second_factor_required') {
      showSecond(r);
    } else {
      throw new Error('unexpected login result');
    }
  };

  const showPrimary = (message) => {
    step?.destroy();
    step = null;
    notice = message ?? null;
    const parts = [];
    if (notice) parts.push(h('div', { class: 'notice notice-error', role: 'alert' }, notice));

    if (methods.includes('passkey')) {
      if (webauthnAvailable()) {
        const button = h('button', { type: 'button', class: 'primary block', dataset: { action: 'passkey-login' } }, icon('key'), t('auth.login.passkey'));
        const err = formError();
        button.addEventListener('click', () =>
          withBusy(button, async () => {
            err.hidden = true;
            try {
              const begin = await authPost('/auth/passkey/login/begin', {}, s.signal);
              const credential = await getAssertion(begin.options, { signal: s.signal });
              handleResult(await authPost('/auth/passkey/login/finish', { ceremony_id: begin.ceremony_id, credential }, s.signal));
            } catch (e) {
              if (e?.name === 'AbortError') return;
              err.textContent = errorMessage(e);
              err.hidden = false;
            }
          }),
        );
        parts.push(h('div', { class: 'stack' }, button, err));
      } else {
        parts.push(h('p', { class: 'notice' }, t('auth.login.noWebauthn')));
      }
    }

    if (methods.includes('password')) {
      if (methods.includes('passkey')) parts.push(h('div', { class: 'auth-divider' }, t('auth.orPassword')));
      const user = field({ label: t('auth.username'), name: 'username', value: username, required: true, autocomplete: 'username', attrs: { autocapitalize: 'none', spellcheck: 'false', readonly: lockUsername || undefined } });
      const pass = field({ label: t('auth.password'), name: 'password', type: 'password', required: true, autocomplete: 'current-password' });
      const form = h('form', { class: 'form', dataset: { form: 'password-login' } }, user.el, pass.el, formError(), h('div', { class: 'form-actions' }, submitButton(t('auth.login.submit'), { primary: !methods.includes('passkey') })));
      bindForm(form, async (v) => {
        try {
          handleResult(await authPost('/auth/password/login', { username: v.username.trim(), password: v.password }, s.signal));
        } catch (e) {
          pass.input.value = '';
          throw e;
        }
      });
      parts.push(form);
    }
    replace(el, parts);
  };

  const showSecond = (result) => {
    step?.destroy();
    step = SecondFactor({
      result,
      onResult: (r) => {
        try {
          handleResult(r);
        } catch (e) {
          setFormError(el, errorMessage(e));
        }
      },
      onBack: (e) => showPrimary(e ? t('auth.ticketExpired') : null),
    });
    replace(el, step.el);
  };

  showPrimary();
  s.add(() => step?.destroy());
  return s.component(el, { showSecond, handleResult });
}

/**
 * The re-authentication handler (registered with api.setReauthHandler in app.js):
 * asks the user to confirm with a passkey or password + second factor. Resolves
 * true on success, false when dismissed. If the user signed in as somebody else,
 * the page reloads (the old session was revoked by the server).
 */
export async function reauthenticate() {
  const before = session.get().user;
  let panel = null;
  const d = openDialog({
    title: t('auth.reauth.title'),
    content: (close) => {
      panel = LoginPanel({
        username: before?.username ?? '',
        lockUsername: !!before,
        onLoggedIn: (user) => {
          if (before && user.id !== before.id) {
            location.reload();
            return;
          }
          setUser(user);
          close(true);
        },
      });
      return { el: h('div', { class: 'stack' }, h('p', null, t('auth.reauth.explain')), panel.el), destroy: () => panel.destroy() };
    },
  });
  return (await d.result) === true;
}
