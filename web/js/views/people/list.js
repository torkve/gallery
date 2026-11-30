// /people — named people with covers and counts; select several to merge them.

import { h, uid } from '../../core/dom.js';
import { formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { hasRole } from '../../core/session.js';
import { openDialog } from '../../core/ui/dialog.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { faceImg, peopleTabs } from './common.js';
import './strings.js';

export default async function PeopleView(ctx) {
  const showHidden = ctx.query.get('hidden') === '1';
  const q = ctx.query.get('q') ?? '';
  const editor = hasRole('editor');
  const people = [];
  for await (const items of ctx.api.pages('/people', { query: { hidden: showHidden || undefined, q: q || undefined, limit: 200 } })) people.push(...items);

  const selected = new Set();
  const grid = h('ul', { class: 'people-grid', dataset: { testid: 'people-grid' } });
  const bar = h('div', { class: 'people-selbar', hidden: true, role: 'region', 'aria-label': t('people.select') });

  function card(p) {
    const cbId = uid('person-sel');
    const cb = editor ? h('input', {
      type: 'checkbox', id: cbId, class: 'people-card-check', 'aria-label': t('people.selectPerson', { name: p.name }),
      on: {
        change: () => {
          if (cb.checked) selected.add(p.id);
          else selected.delete(p.id);
          li.classList.toggle('selected', cb.checked);
          renderBar();
        },
      },
    }) : null;
    const li = h('li', { class: ['people-card', p.hidden && 'is-hidden'], dataset: { personId: p.id } },
      h('a', { class: 'people-card-link', href: `/people/${p.id}` },
        faceImg(p.cover_face_id, { size: 'lg', name: p.name }),
        h('span', { class: 'people-card-name' }, p.name || t('people.unnamed')),
        h('span', { class: 'people-card-meta muted small' }, t('people.faces', { count: p.face_count })),
        p.suggestion_count ? h('span', { class: 'badge badge-accent people-card-sugg', title: t('people.suggestionsCount', { count: p.suggestion_count }) }, formatNumber(p.suggestion_count)) : null,
        p.hidden ? h('span', { class: 'badge' }, t('people.hiddenBadge')) : null),
      cb);
    return li;
  }

  function renderBar() {
    bar.hidden = selected.size === 0;
    bar.replaceChildren(
      h('span', null, t('people.selected', { count: selected.size })),
      h('button', { type: 'button', class: 'primary', disabled: selected.size < 2, dataset: { action: 'merge-people' }, on: { click: merge } }, t('people.merge')),
      h('button', { type: 'button', dataset: { action: 'clear-selection' }, on: { click: clearSel } }, t('people.clearSelection')));
  }

  function clearSel() {
    selected.clear();
    for (const cb of grid.querySelectorAll('.people-card-check')) cb.checked = false;
    for (const li of grid.querySelectorAll('.people-card.selected')) li.classList.remove('selected');
    renderBar();
  }

  async function merge() {
    const chosen = people.filter((p) => selected.has(p.id));
    if (chosen.length < 2) return;
    const name = uid('merge-into');
    const d = openDialog({
      title: t('people.mergeTitle'),
      content: () => h('form', { class: 'form', dataset: { form: 'merge-people' } },
        h('p', null, t('people.mergeInto')),
        h('fieldset', { class: 'stack' }, chosen.map((p, i) => {
          const id = uid('mi');
          return h('div', { class: 'field-inline' },
            h('input', { type: 'radio', id, name, value: String(p.id), checked: i === 0 }),
            h('label', { for: id }, faceImg(p.cover_face_id, { size: 'sm', name: p.name }), ` ${p.name} (${t('people.faces', { count: p.face_count })})`));
        }))),
      actions: [
        { label: t('common.cancel'), value: null },
        { label: t('people.merge'), primary: true, run: () => {
          const v = d.el.querySelector(`input[name="${name}"]:checked`);
          d.close(v ? Number(v.value) : null);
          return false;
        } },
      ],
    });
    const into = await d.result;
    if (!into) return;
    try {
      await ctx.api.post('/people/merge', { people: chosen.map((p) => p.id).filter((id) => id !== into), into });
      toast(t('people.merged'), { type: 'success' });
      ctx.navigate(location.pathname + location.search, { replace: true });
    } catch (e) {
      toastError(e);
    }
  }

  grid.append(...people.map(card));
  renderBar();

  const params = (patch) => {
    const p = new URLSearchParams(ctx.query);
    for (const [k, v] of Object.entries(patch)) {
      if (v === null || v === '' || v === false) p.delete(k);
      else p.set(k, v);
    }
    const s = p.toString();
    return s ? `/people?${s}` : '/people';
  };
  const searchId = uid('people-q');
  const search = h('input', { id: searchId, type: 'search', name: 'q', value: q, placeholder: t('people.search'), autocomplete: 'off' });
  let timer = 0;
  search.addEventListener('input', () => {
    clearTimeout(timer);
    timer = setTimeout(() => ctx.navigate(params({ q: search.value.trim() }), { replace: true }), 300);
  });
  ctx.scope.add(() => clearTimeout(timer));
  const hiddenId = uid('people-hidden');
  const hiddenCb = h('input', { type: 'checkbox', id: hiddenId, checked: showHidden, on: { change: () => ctx.navigate(params({ hidden: hiddenCb.checked ? '1' : null })) } });

  const el = h('section', { class: 'view view-wide view-people' },
    h('div', { class: 'view-header' }, h('h1', null, t('people.title'))),
    peopleTabs(ctx.path),
    h('div', { class: 'row people-toolbar' },
      h('label', { class: 'visually-hidden', for: searchId }, t('people.search')), search,
      h('div', { class: 'field-inline' }, hiddenCb, h('label', { for: hiddenId }, t('people.showHidden')))),
    bar,
    people.length ? grid : h('p', { class: 'muted empty-note' }, t('people.empty')));
  return {
    el,
    update(c) {
      // Typing in the search box updates ?q=; keep focus by re-rendering only the list.
      if (c.query.get('hidden') === ctx.query.get('hidden') && (c.query.get('q') ?? '') === (search.value.trim())) {
        ctx.query = c.query;
        return reloadList(c);
      }
      return false;
    },
  };

  async function reloadList(c) {
    const next = [];
    for await (const items of c.api.pages('/people', { query: { hidden: showHidden || undefined, q: c.query.get('q') || undefined, limit: 200 } })) next.push(...items);
    people.splice(0, people.length, ...next);
    selected.clear();
    grid.replaceChildren(...people.map(card));
    renderBar();
    const empty = el.querySelector('.empty-note');
    if (people.length && empty) empty.replaceWith(grid);
    else if (!people.length && grid.isConnected) grid.replaceWith(h('p', { class: 'muted empty-note' }, t('people.empty')));
    return true;
  }
}
