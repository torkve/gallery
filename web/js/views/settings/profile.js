// /settings — profile (display name) and preferences (language, theme).

import { h } from '../../core/dom.js';
import { formatDate } from '../../core/format.js';
import { getLang, langPreference, LANGS, setLang, t } from '../../core/i18n.js';
import { setUser } from '../../core/session.js';
import { getTheme, setTheme } from '../../core/theme.js';
import { bindForm, field, formError, submitButton } from '../../core/ui/form.js';
import { toast } from '../../core/ui/toast.js';
import { card, settingsHeader } from './common.js';

const LANG_NAMES = { en: 'English', ru: 'Русский' };

export default async function ProfileView(ctx) {
  const account = await ctx.api.get('/account');
  const user = account.user;

  const display = field({ label: t('auth.displayName'), name: 'display_name', value: user.display_name, required: true, autocomplete: 'name', attrs: { maxlength: '100' } });
  const form = h('form', { class: 'form', dataset: { form: 'profile' } }, display.el, formError(), h('div', { class: 'form-actions' }, submitButton(t('common.save'))));
  bindForm(form, async (v) => {
    const updated = await ctx.api.patch('/account', { display_name: v.display_name.trim() });
    setUser(updated.user);
    toast(t('settings.saved'), { type: 'success' });
  });

  const lang = field({
    label: t('settings.language'),
    name: 'lang',
    type: 'select',
    value: langPreference(),
    options: [{ value: 'auto', label: t('settings.languageAuto', { lang: LANG_NAMES[getLang()] }) }, ...LANGS.map((l) => ({ value: l, label: LANG_NAMES[l] }))],
  });
  lang.input.addEventListener('change', () => setLang(lang.input.value));

  const theme = field({
    label: t('settings.theme'),
    name: 'theme',
    type: 'select',
    value: getTheme(),
    options: [
      { value: 'auto', label: t('settings.themeAuto') },
      { value: 'light', label: t('settings.themeLight') },
      { value: 'dark', label: t('settings.themeDark') },
    ],
  });
  theme.input.addEventListener('change', () => setTheme(theme.input.value));

  return h('section', { class: 'view view-settings' },
    settingsHeader(ctx),
    card(t('settings.profile'), null,
      h('dl', { class: 'kv' },
        h('dt', null, t('auth.username')), h('dd', { class: 'mono' }, user.username),
        h('dt', null, t('settings.role')), h('dd', null, t(`role.${user.role}`)),
        h('dt', null, t('settings.memberSince')), h('dd', null, formatDate(account.created_at))),
      h('div', { class: 'stack' }, form)),
    card(t('settings.preferences'), null, h('div', { class: 'form' }, lang.el, theme.el)),
  );
}
