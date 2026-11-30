// Create (/searches/new, optionally ?ast=<SearchQuery JSON> from the ad-hoc bar)
// or edit (/searches/:id/edit) a saved search with the builder.

import { ApiError } from '../../core/api.js';
import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { bus } from '../../core/store.js';
import { bindForm, field, formError, setFormError, submitButton } from '../../core/ui/form.js';
import { toast } from '../../core/ui/toast.js';
import { deleteSearch } from './actions.js';
import { createBuilder } from './builder.js';
import { fromAst, newGroup, newRule, toAst } from './query.js';
import './strings.js';

export default async function EditSearchView(ctx) {
  const isNew = ctx.route.meta.mode === 'new';
  let sv = null;
  let root;
  if (isNew) {
    let ast = null;
    try {
      ast = JSON.parse(ctx.query.get('ast') ?? 'null');
    } catch {
      ast = null;
    }
    root = ast ? fromAst(ast) : newGroup('all', [newRule('text')]);
  } else {
    sv = await ctx.api.get(`/searches/${Number(ctx.params.id)}`);
    root = fromAst(sv.query);
  }

  const name = field({ label: t('common.name'), name: 'name', value: sv?.name ?? '', required: true, attrs: { maxlength: 200 } });
  const builder = ctx.scope.own(createBuilder({ api: ctx.api, root }));
  const cancel = h('a', { class: 'button', href: sv ? `/searches/${sv.id}` : '/searches' }, t('common.cancel'));
  const del = sv ? h('button', { type: 'button', class: 'danger', on: { click: async () => {
    if (await deleteSearch(ctx.api, sv)) ctx.navigate('/searches');
  } } }, t('common.delete')) : null;
  const form = h('form', { class: 'form stack search-edit-form' },
    name.el,
    h('div', { class: 'field' }, h('span', { class: 'field-label' }, t('search.edit.criteria')), builder.el),
    formError(),
    h('div', { class: 'form-actions row' }, submitButton(isNew ? t('search.edit.create') : t('common.save')), cancel, h('span', { class: 'spacer' }), del));

  bindForm(form, async (values) => {
    if (builder.problems().length) {
      setFormError(form, t('search.edit.incomplete'));
      return;
    }
    const query = toAst(builder.root);
    try {
      const out = isNew
        ? await ctx.api.post('/searches', { name: values.name.trim(), query })
        : await ctx.api.patch(`/searches/${sv.id}`, { name: values.name.trim(), query });
      bus.emit('searches:changed', { id: out.id });
      toast(isNew ? t('search.edit.created', { name: out.name }) : t('search.edit.saved'), { type: 'success' });
      ctx.navigate(`/searches/${out.id}`);
    } catch (e) {
      // Names are unique (case-insensitive): say so in this form's words.
      if (e instanceof ApiError && (e.code === 'already_exists' || e.code === 'conflict')) {
        setFormError(form, t('search.edit.nameTaken'));
        return;
      }
      throw e;
    }
  });

  return h('section', { class: 'view view-search-edit' },
    h('div', { class: 'view-header' }, h('h1', null, isNew ? t('search.edit.newTitle') : t('search.edit.title', { name: sv.name }))),
    h('div', { class: 'card' }, form));
}
