// Suggestions review: "Is this X?" cards with keyboard confirm/reject and batch
// actions. /people/suggestions, and the Suggestions tab of a person.

import { createPager } from '../../core/api.js';
import { announce, h, uid } from '../../core/dom.js';
import { formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { shortcut } from '../../core/keys.js';
import { hasRole } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { faceImg, peopleTabs } from './common.js';
import './strings.js';

/**
 * The review list as a component.
 * @param {object} ctx view context (api, scope)
 * @param {{ person?: number }} [opts]
 */
export function createSuggestionsReview(ctx, { person } = {}) {
  const editor = hasRole('editor');
  const pager = createPager(ctx.api, '/faces/suggestions', { query: { person, limit: 60 } });
  const list = h('ul', { class: 'sugg-list', role: 'list', dataset: { testid: 'suggestions' } });
  const empty = h('p', { class: 'muted', hidden: true }, t('people.sugg.empty'));
  const more = h('button', { type: 'button', hidden: true, on: { click: () => load() } }, t('common.loadMore'));
  const selected = new Set();
  const selCount = h('span', { class: 'muted' });
  const confirmSel = h('button', { type: 'button', class: 'primary', disabled: true, dataset: { action: 'confirm-selected' }, on: { click: () => batch('confirm') } }, t('people.sugg.confirmSelected'));
  const rejectSel = h('button', { type: 'button', disabled: true, dataset: { action: 'reject-selected' }, on: { click: () => batch('reject') } }, t('people.sugg.rejectSelected'));
  const allId = uid('sugg-all');
  const all = h('input', {
    type: 'checkbox', id: allId,
    on: {
      change: () => {
        for (const cb of list.querySelectorAll('.sugg-check')) {
          cb.checked = all.checked;
          const id = Number(cb.closest('li').dataset.faceId);
          if (all.checked) selected.add(id);
          else selected.delete(id);
        }
        renderSel();
      },
    },
  });
  const toolbar = editor ? h('div', { class: 'row sugg-toolbar' },
    h('div', { class: 'field-inline' }, all, h('label', { for: allId }, t('people.sugg.selectAll'))),
    selCount, confirmSel, rejectSel) : null;

  function renderSel() {
    selCount.textContent = selected.size ? t('people.selected', { count: selected.size }) : '';
    confirmSel.disabled = rejectSel.disabled = selected.size === 0;
  }

  function card(f) {
    const cb = editor ? h('input', {
      type: 'checkbox', class: 'sugg-check', 'aria-label': t('people.sugg.question', { name: f.person_name ?? '?' }),
      on: { change: () => { if (cb.checked) selected.add(f.id); else selected.delete(f.id); renderSel(); } },
    }) : null;
    const yes = h('button', { type: 'button', class: 'primary', dataset: { action: 'yes' }, disabled: !editor, on: { click: () => decide(li, f, 'confirm') } }, t('people.sugg.yes'));
    const no = h('button', { type: 'button', dataset: { action: 'no' }, disabled: !editor, on: { click: () => decide(li, f, 'reject') } }, t('people.sugg.no'));
    const li = h('li', { class: 'sugg-card', tabindex: '0', dataset: { faceId: f.id, personId: f.person_id ?? '' } },
      cb,
      h('a', { href: `/?view=${f.media_id}`, class: 'sugg-face', title: t('people.facePhoto') }, faceImg(f.id, { size: 'lg', alt: t('people.viewer.faceUnknown') })),
      h('div', { class: 'sugg-body' },
        h('p', { class: 'sugg-question' }, t('people.sugg.question', { name: f.person_name ?? '?' })),
        f.score !== null && f.score !== undefined ? h('p', { class: 'muted small' }, t('people.sugg.score', { value: formatNumber(Math.round(f.score * 100) / 100) })) : null,
        h('div', { class: 'row' }, yes, no)));
    return li;
  }

  async function decide(li, f, what) {
    if (!editor || li.dataset.busy) return;
    li.dataset.busy = '1';
    const next = li.nextElementSibling ?? li.previousElementSibling;
    try {
      if (what === 'confirm') await ctx.api.post(`/faces/${f.id}/confirm`, {});
      else await ctx.api.post(`/faces/${f.id}/reject`, {});
      selected.delete(f.id);
      li.remove();
      renderSel();
      announce(t(what === 'confirm' ? 'people.sugg.confirmed' : 'people.sugg.rejected'));
      bus.emit('media:changed', { ids: [f.media_id] });
      if (next && next.classList.contains('sugg-card')) next.focus();
      if (!list.children.length) {
        if (pager.done) empty.hidden = false;
        else await load();
      }
    } catch (e) {
      delete li.dataset.busy;
      toastError(e);
    }
  }

  async function batch(what) {
    const ids = Array.from(selected);
    let n = 0;
    for (const id of ids) {
      const li = list.querySelector(`li[data-face-id="${id}"]`);
      try {
        await ctx.api.post(`/faces/${id}/${what}`, {});
        li?.remove();
        selected.delete(id);
        n += 1;
      } catch (e) {
        toastError(e);
        break;
      }
    }
    all.checked = false;
    renderSel();
    toast(t('people.sugg.batchDone', { count: n }), { type: 'success' });
    bus.emit('media:changed', { ids: [] });
    if (!list.children.length) {
      if (pager.done) empty.hidden = false;
      else await load();
    }
  }

  async function load() {
    const items = await pager.more();
    list.append(...items.map(card));
    more.hidden = pager.done;
    empty.hidden = list.children.length > 0;
  }

  // Keyboard review on the focused card.
  const onKey = (e) => {
    const li = e.target instanceof Element ? e.target.closest('.sugg-card') : null;
    if (!li || e.target !== li) return;
    if (e.key === 'y' || e.key === 'Y' || e.key === 'Enter') {
      e.preventDefault();
      li.querySelector('[data-action=yes]')?.click();
    } else if (e.key === 'n' || e.key === 'N' || e.key === 'Delete') {
      e.preventDefault();
      li.querySelector('[data-action=no]')?.click();
    } else if (e.key === 'ArrowDown' || e.key === 'ArrowRight') {
      e.preventDefault();
      li.nextElementSibling?.focus();
    } else if (e.key === 'ArrowUp' || e.key === 'ArrowLeft') {
      e.preventDefault();
      li.previousElementSibling?.focus();
    }
  };
  list.addEventListener('keydown', onKey);

  const el = h('div', { class: 'sugg-review stack' },
    editor ? h('p', { class: 'muted small' }, t('people.sugg.hint')) : null,
    toolbar, list, empty, more);
  return {
    el,
    ready: load(),
    focusFirst() {
      list.querySelector('.sugg-card')?.focus();
    },
  };
}

export default async function SuggestionsView(ctx) {
  const review = createSuggestionsReview(ctx);
  await review.ready;
  ctx.scope.add(shortcut('j', () => review.focusFirst(), { description: 'people.tab.suggestions', group: 'shortcuts.group.people' }));
  return h('section', { class: 'view view-wide view-people-suggestions' },
    h('div', { class: 'view-header' }, h('h1', null, t('people.title'))),
    peopleTabs(ctx.path),
    review.el);
}
