// /people/:id — a person: the shared media grid filtered by the person, their
// faces (split: move selected faces to a new or another person, or reject them),
// their pending suggestions and phone links; rename, hide, choose cover, merge,
// delete.
//
// The Faces tab lists GET /people/{id}/faces (assigned faces: `confirmed` and
// `manual`, or one of them via ?fstate=).

import { createPager } from '../../core/api.js';
import { h, uid } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { reload as rerender } from '../../core/router.js';
import { hasRole } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { confirmDialog, openDialog, promptDialog } from '../../core/ui/dialog.js';
import { menuButton } from '../../core/ui/menu.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { createMediaGrid } from '../../media/grid.js';
import { assignToPerson, faceImg, linkSourceLabel, pickPersonDialog } from './common.js';
import { createSuggestionsReview } from './suggestions.js';
import './strings.js';

const TABS = ['photos', 'faces', 'suggestions', 'links'];

const FACE_STATES = ['confirmed', 'manual'];

/**
 * Pages through the assigned faces of a person (GET /people/{id}/faces): one
 * `state`, or all assigned ones (`confirmed`, then `manual`).
 */
export function createPersonFaces(api, personId, { batch = 60, state = null } = {}) {
  const states = state ? [state] : FACE_STATES;
  let i = 0;
  const pagerFor = (st) => createPager(api, `/people/${personId}/faces`, { query: { state: st, limit: batch } });
  let pager = pagerFor(states[0]);
  return {
    get done() {
      return i >= states.length - 1 && pager.done;
    },
    async more() {
      // A state that runs out continues with the next one in the same page.
      const out = [];
      for (;;) {
        out.push(...(await pager.more()));
        if (!pager.done || i >= states.length - 1 || out.length >= batch) return out;
        i += 1;
        pager = pagerFor(states[i]);
      }
    },
  };
}

export default async function PersonView(ctx) {
  const id = Number(ctx.params.id);
  let person = await ctx.api.get(`/people/${id}`);
  const editor = hasRole('editor');
  const tab = TABS.includes(ctx.query.get('tab')) ? ctx.query.get('tab') : 'photos';

  // The same URL would only reach update(): re-render to show the new state.
  const reload = () => rerender();

  async function rename() {
    const name = await promptDialog({ title: t('people.renameTitle'), label: t('people.picker.label'), value: person.name, maxLength: 200 });
    if (!name || name === person.name) return;
    try {
      person = await ctx.api.patch(`/people/${id}`, { name });
      toast(t('people.renamed'), { type: 'success' });
      reload();
    } catch (e) {
      toastError(e);
    }
  }

  async function toggleHidden() {
    try {
      person = await ctx.api.patch(`/people/${id}`, { hidden: !person.hidden });
      toast(t(person.hidden ? 'people.hidden' : 'people.shown'));
      reload();
    } catch (e) {
      toastError(e);
    }
  }

  async function chooseCover() {
    const faces = createPersonFaces(ctx.api, id, { batch: 40 });
    const first = await faces.more();
    const name = uid('cover');
    const shown = new Set();
    const option = (faceId) => {
      shown.add(faceId);
      return h('li', null,
        h('input', { type: 'radio', id: `${name}-${faceId}`, name, value: String(faceId), checked: person.cover_face_id === faceId }),
        h('label', { for: `${name}-${faceId}` }, faceImg(faceId, { size: 'md', alt: t('people.viewer.faceOf', { name: person.name }) })));
    };
    const list = h('ul', { class: 'face-choice' },
      h('li', null, h('input', { type: 'radio', id: `${name}-auto`, name, value: '', checked: !person.cover_face_id }), h('label', { for: `${name}-auto` }, faceImg(null, { size: 'md', name: person.name }), t('people.coverAuto'))),
      // The current cover first, wherever it is in the person's photos.
      person.cover_face_id ? option(person.cover_face_id) : null,
      first.filter((f) => !shown.has(f.id)).map((f) => option(f.id)));
    const more = h('button', {
      type: 'button', hidden: faces.done,
      on: {
        click: async () => {
          more.disabled = true;
          try {
            const next = await faces.more();
            list.append(...next.filter((f) => !shown.has(f.id)).map((f) => option(f.id)));
          } catch (e) {
            toastError(e);
          } finally {
            more.disabled = false;
            more.hidden = faces.done;
          }
        },
      },
    }, t('people.facesMore'));
    const d = openDialog({
      title: t('people.coverTitle'),
      wide: true,
      content: () => h('form', { class: 'form', dataset: { form: 'cover' } }, list, more),
      actions: [
        { label: t('common.cancel'), value: null },
        { label: t('common.save'), primary: true, run: () => { const v = d.el.querySelector(`input[name="${name}"]:checked`); d.close(v ? v.value : null); return false; } },
      ],
    });
    const v = await d.result;
    if (v === null) return;
    try {
      person = await ctx.api.patch(`/people/${id}`, { cover_face_id: v === '' ? null : Number(v) });
      toast(t('people.coverSet'), { type: 'success' });
      reload();
    } catch (e) {
      toastError(e);
    }
  }

  async function mergeInto() {
    const target = await pickPersonDialog({ api: ctx.api, title: t('people.mergeWith'), allowCreate: false, exclude: [id] });
    if (!target?.id) return;
    try {
      await ctx.api.post('/people/merge', { people: [id], into: target.id });
      toast(t('people.merged'), { type: 'success' });
      ctx.navigate(`/people/${target.id}`, { replace: true });
    } catch (e) {
      toastError(e);
    }
  }

  async function remove() {
    const ok = await confirmDialog({ title: t('people.delete'), message: t('people.deleteConfirm', { name: person.name }), confirm: t('common.delete'), danger: true });
    if (!ok) return;
    try {
      await ctx.api.del(`/people/${id}`);
      toast(t('people.deleted'));
      ctx.navigate('/people', { replace: true });
    } catch (e) {
      toastError(e);
    }
  }

  const actions = editor ? h('div', { class: 'actions' },
    h('button', { type: 'button', dataset: { action: 'rename-person' }, on: { click: rename } }, t('people.rename')),
    menuButton({
      label: t('common.more'), icon: 'more',
      items: () => [
        { label: t(person.hidden ? 'people.unhide' : 'people.hide'), run: toggleHidden },
        { label: t('people.chooseCover'), run: chooseCover },
        { label: t('people.mergeWith'), run: mergeInto },
        { separator: true },
        { label: t('people.delete'), run: remove, danger: true },
      ],
    })) : null;

  const tabHref = (k) => {
    const q = new URLSearchParams();
    if (k !== 'photos') q.set('tab', k);
    const s = q.toString();
    return `/people/${id}${s ? `?${s}` : ''}`;
  };
  const tabNav = h('nav', { 'aria-label': person.name },
    h('ul', { class: 'tabs' }, TABS.map((k) => h('li', null, h('a', {
      href: tabHref(k), 'aria-current': k === tab ? 'page' : undefined, dataset: { tab: k },
    }, t(k === 'links' ? 'people.detail.links' : `people.detail.${k}`))))));

  let body;
  let grid = null;
  if (tab === 'photos') {
    grid = createMediaGrid(ctx, { query: { person: id }, group: 'day', empty: t('people.facesNone') });
    body = grid.el;
  } else if (tab === 'faces') {
    body = facesTab();
  } else if (tab === 'suggestions') {
    const review = createSuggestionsReview(ctx, { person: id });
    await review.ready;
    body = review.el;
  } else {
    body = linksTab();
  }

  function linksTab() {
    const links = person.links ?? [];
    if (!links.length) return h('p', { class: 'muted' }, t('people.links.none'));
    return h('ul', { class: 'person-links', dataset: { testid: 'person-links' } }, links.map((l) => h('li', { class: 'row-between' },
      h('span', null,
        h('span', { class: 'badge' }, linkSourceLabel(l.source)), ' ',
        h('strong', null, l.label || l.external_id), ' ',
        l.device_id ? h('span', { class: 'muted small' }, t('people.links.device', { id: l.device_id })) : null),
      editor ? h('button', { type: 'button', class: 'danger', dataset: { action: 'remove-link' }, on: { click: () => removeLink(l) } }, t('people.links.remove')) : null)));
  }

  async function removeLink(l) {
    const ok = await confirmDialog({ title: t('people.links.remove'), message: t('people.links.removeConfirm', { name: l.label || l.external_id }), confirm: t('people.links.remove'), danger: true });
    if (!ok) return;
    try {
      person = await ctx.api.del(`/people/${id}/links`, { query: { source: l.source, external_id: l.external_id, device_id: l.device_id ?? undefined } });
      toast(t('people.links.removed'));
      reload();
    } catch (e) {
      toastError(e);
    }
  }

  function facesTab() {
    const fstate = FACE_STATES.includes(ctx.query.get('fstate')) ? ctx.query.get('fstate') : '';
    const faces = createPersonFaces(ctx.api, id, { state: fstate || null });
    const stateSel = h('select', { name: 'fstate', 'aria-label': t('people.facesState'), title: t('people.facesState'), dataset: { testid: 'faces-state' } },
      ['', ...FACE_STATES].map((v) => h('option', { value: v, selected: v === fstate }, t(`people.facesState.${v || 'all'}`))));
    stateSel.addEventListener('change', () => {
      const q = new URLSearchParams({ tab: 'faces' });
      if (stateSel.value) q.set('fstate', stateSel.value);
      ctx.navigate(`/people/${id}?${q}`);
    });
    const selected = new Set();
    const list = h('ul', { class: 'face-grid', dataset: { testid: 'person-faces' } });
    const status = h('p', { class: 'muted' }, t('people.facesLoading'));
    const more = h('button', { type: 'button', hidden: true, on: { click: () => load() } }, t('people.facesMore'));
    const count = h('span', { class: 'muted' });
    const btns = editor ? [
      h('button', { type: 'button', dataset: { action: 'split-new' }, on: { click: () => moveTo('new') } }, t('people.split.new')),
      h('button', { type: 'button', dataset: { action: 'split-other' }, on: { click: () => moveTo('other') } }, t('people.split.other')),
      h('button', { type: 'button', class: 'danger', dataset: { action: 'split-reject' }, on: { click: rejectSel } }, t('people.split.remove')),
    ] : [];
    const bar = h('div', { class: 'people-selbar', hidden: true }, count, btns);
    const renderSel = () => {
      bar.hidden = selected.size === 0;
      count.textContent = t('people.split.selected', { count: selected.size });
    };

    function tile(f) {
      const cbId = uid('face');
      const cb = editor ? h('input', { type: 'checkbox', id: cbId, class: 'face-check', on: { change: () => { if (cb.checked) selected.add(f.id); else selected.delete(f.id); li.classList.toggle('selected', cb.checked); renderSel(); } } }) : null;
      const li = h('li', { class: 'face-tile', dataset: { faceId: f.id, mediaId: f.media_id } },
        h('label', { for: cbId }, faceImg(f.id, { size: 'lg', alt: t('people.viewer.faceOf', { name: person.name }) })),
        cb,
        h('a', { class: 'face-tile-photo small', href: `/people/${id}?view=${f.media_id}` }, t('people.facePhoto')));
      return li;
    }

    async function load() {
      try {
        const items = await faces.more();
        list.append(...items.map(tile));
        more.hidden = faces.done;
        status.hidden = true;
        if (!list.children.length && faces.done) {
          status.textContent = t('people.facesNone');
          status.hidden = false;
        } else if (!items.length && !faces.done) {
          await load();
        }
      } catch (e) {
        toastError(e);
      }
    }

    async function moveTo(kind) {
      const ids = Array.from(selected);
      if (!ids.length) return;
      let target;
      if (kind === 'new') {
        const name = await promptDialog({ title: t('people.split.newTitle'), label: t('people.picker.label'), maxLength: 200 });
        if (!name) return;
        target = { name };
      } else {
        target = await pickPersonDialog({ api: ctx.api, title: t('people.split.other'), exclude: [id] });
        if (!target) return;
      }
      try {
        await assignToPerson(ctx.api, { faces: ids }, target);
        done(ids, 'people.split.done');
      } catch (e) {
        toastError(e);
      }
    }

    async function rejectSel() {
      const ids = Array.from(selected);
      try {
        for (const f of ids) await ctx.api.post(`/faces/${f}/reject`, {});
        done(ids, 'people.split.removed');
      } catch (e) {
        toastError(e);
      }
    }

    function done(ids, key) {
      for (const f of ids) list.querySelector(`li[data-face-id="${f}"]`)?.remove();
      selected.clear();
      renderSel();
      toast(t(key, { count: ids.length }), { type: 'success' });
      bus.emit('media:changed', { ids: [] });
    }

    load();
    return h('div', { class: 'stack' }, h('div', { class: 'row' }, stateSel), bar, status, list, more);
  }

  const el = h('section', { class: 'view view-wide view-person', dataset: { personId: id } },
    h('p', { class: 'small' }, h('a', { href: '/people' }, t('people.back'))),
    h('div', { class: 'view-header person-header' },
      faceImg(person.cover_face_id, { size: 'lg', name: person.name }),
      h('div', null,
        h('h1', null, person.name || t('people.unnamed')),
        h('p', { class: 'muted small' },
          t('people.faces', { count: person.face_count }),
          person.suggestion_count ? ` · ${t('people.suggestionsCount', { count: person.suggestion_count })}` : '',
          person.hidden ? ` · ${t('people.hiddenBadge')}` : '')),
      actions),
    tabNav,
    body);

  if (grid) await grid.ready;
  return {
    el,
    title: person.name,
    destroy: () => grid?.destroy(),
    update(c) {
      const curTab = TABS.includes(c.query.get('tab')) ? c.query.get('tab') : 'photos';
      if (curTab !== tab) return false;
      if (grid) return grid.update(c);
      // Other tabs: only the viewer key may change without a re-render.
      const a = new URLSearchParams(c.query);
      const b = new URLSearchParams(ctx.query);
      a.delete('view');
      b.delete('view');
      return a.toString() === b.toString() ? true : false;
    },
  };
}
