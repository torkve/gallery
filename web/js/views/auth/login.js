// /login — passkey or password + second factor.

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { lastKnownUserId, safeNext, setUser } from '../../core/session.js';
import { LoginPanel } from './flows.js';

export default function LoginView(ctx) {
  const next = safeNext(ctx.query.get('next'));
  const panel = ctx.scope.own(
    LoginPanel({
      onLoggedIn: (user) => {
        const previous = lastKnownUserId();
        if (previous !== null && previous !== user.id) {
          // A different user after an expired session: drop all in-memory state.
          location.assign(next);
          return;
        }
        setUser(user, { setupRequired: false });
        ctx.navigate(next, { replace: true });
      },
    }),
  );
  return h('section', { class: 'auth-card view-login' },
    h('div', { class: 'brand' }, icon('logo'), t('app.name')),
    h('h1', null, t('auth.login.title')),
    panel.el,
    h('p', { class: 'muted small' }, t('auth.login.invitePrompt'), ' ', h('a', { href: '/invite' }, t('auth.login.inviteLink'))),
  );
}
