// Shared pieces of the people views: tabs, face crops, the person picker
// (typeahead over existing people with "create new"), and the operations that need
// more than one API call.

import { apiUrl } from '../../core/api.js';
import { h, uid } from '../../core/dom.js';
import { hasKey, t } from '../../core/i18n.js';
import { openDialog } from '../../core/ui/dialog.js';
import { tabs } from '../../core/ui/tabs.js';
import { toast } from '../../core/ui/toast.js';
import './strings.js';

/** The tab strip of /people, /people/unknown, /people/suggestions. */
export function peopleTabs(path) {
  return tabs([
    { href: '/people', label: t('people.tab.named') },
    { href: '/people/unknown', label: t('people.tab.unknown') },
    { href: '/people/suggestions', label: t('people.tab.suggestions') },
  ], path, { label: t('people.title') });
}

/** An <img> of a face crop (or a placeholder initial when there is no face). */
export function faceImg(faceId, { alt = '', size = 'md', name } = {}) {
  if (!faceId) {
    const initial = (name ?? '?').trim().charAt(0).toUpperCase() || '?';
    return h('span', { class: ['face-crop', `face-crop-${size}`, 'face-crop-empty'], 'aria-hidden': alt ? undefined : 'true', role: alt ? 'img' : undefined, 'aria-label': alt || undefined }, initial);
  }
  return h('img', { class: ['face-crop', `face-crop-${size}`], src: apiUrl(`/faces/${faceId}/crop`), alt, loading: 'lazy', decoding: 'async', draggable: 'false' });
}

/** All people (one list; small collections), including hidden ones. */
export async function loadAllPeople(api) {
  const out = [];
  for await (const items of api.pages('/people', { query: { hidden: true, limit: 500 } })) out.push(...items);
  return out;
}

function norm(s) {
  return String(s ?? '').normalize('NFC').toLocaleLowerCase();
}

/**
 * A typeahead over people. Returns { el, input, value() } where value() is
 * { id, name } for an existing person, { name } for a new one, or null.
 */
export function personPicker({ people, allowCreate = true, exclude = [], onPick, autofocus = true }) {
  const listId = uid('pp-list');
  const inputId = uid('pp');
  const input = h('input', {
    id: inputId, type: 'text', name: 'person', autocomplete: 'off', role: 'combobox', 'aria-autocomplete': 'list',
    'aria-expanded': 'false', 'aria-controls': listId, placeholder: t('people.picker.placeholder'), autofocus: autofocus || undefined, maxlength: '200',
  });
  const list = h('ul', { id: listId, class: 'person-picker-list', role: 'listbox', hidden: true });
  let options = [];
  let active = -1;
  let chosen = null;
  const pool = people.filter((p) => !exclude.includes(p.id));

  function render() {
    const q = norm(input.value.trim());
    const matches = (q ? pool.filter((p) => norm(p.name).includes(q)) : pool).slice(0, 8);
    options = matches.map((p) => ({ id: p.id, name: p.name, label: p.name }));
    const exact = pool.some((p) => norm(p.name) === q);
    if (allowCreate && q && !exact) options.push({ name: input.value.trim(), label: t('people.picker.create', { name: input.value.trim() }), create: true });
    active = options.length ? 0 : -1;
    list.replaceChildren(...(options.length ? options.map((o, i) => h('li', {
      id: `${listId}-${i}`, role: 'option', class: ['person-picker-option', o.create && 'create'], 'aria-selected': String(i === active),
      on: { pointerdown: (e) => { e.preventDefault(); pick(i); } },
    }, o.label)) : [h('li', { class: 'person-picker-empty muted', role: 'presentation' }, t('people.picker.none'))]));
    const open = document.activeElement === input && (q.length > 0 || pool.length > 0);
    list.hidden = !open;
    input.setAttribute('aria-expanded', String(open));
    input.setAttribute('aria-activedescendant', active >= 0 ? `${listId}-${active}` : '');
  }

  function highlight(i) {
    active = i;
    Array.from(list.children).forEach((li, j) => li.setAttribute?.('aria-selected', String(j === i)));
    input.setAttribute('aria-activedescendant', i >= 0 ? `${listId}-${i}` : '');
    list.children[i]?.scrollIntoView?.({ block: 'nearest' });
  }

  function pick(i) {
    const o = options[i];
    if (!o) return;
    chosen = o.create ? { name: o.name } : { id: o.id, name: o.name };
    input.value = o.name;
    list.hidden = true;
    input.setAttribute('aria-expanded', 'false');
    onPick?.(chosen);
  }

  input.addEventListener('input', () => {
    chosen = null;
    render();
  });
  input.addEventListener('focus', render);
  input.addEventListener('blur', () => {
    list.hidden = true;
    input.setAttribute('aria-expanded', 'false');
  });
  input.addEventListener('keydown', (e) => {
    if (e.key === 'ArrowDown' && options.length) {
      e.preventDefault();
      if (list.hidden) render();
      highlight((active + 1) % options.length);
    } else if (e.key === 'ArrowUp' && options.length) {
      e.preventDefault();
      highlight((active - 1 + options.length) % options.length);
    } else if (e.key === 'Enter' && !list.hidden && active >= 0) {
      e.preventDefault();
      e.stopPropagation();
      pick(active);
    } else if (e.key === 'Escape' && !list.hidden) {
      e.preventDefault();
      e.stopPropagation();
      list.hidden = true;
      input.setAttribute('aria-expanded', 'false');
    }
  });

  const el = h('div', { class: 'field person-picker' }, h('label', { for: inputId }, t('people.picker.label')), h('div', { class: 'person-picker-box' }, input, list));
  return {
    el,
    input,
    value() {
      if (chosen) return chosen;
      const v = input.value.trim();
      if (!v) return null;
      const exact = pool.find((p) => norm(p.name) === norm(v));
      if (exact) return { id: exact.id, name: exact.name };
      return allowCreate ? { name: v } : null;
    },
  };
}

/**
 * Asks who a face/cluster is. Resolves to { id, name } (existing), { name } (new)
 * or null.
 */
export async function pickPersonDialog({ api, title, allowCreate = true, exclude = [], extra }) {
  const people = await loadAllPeople(api);
  let picker;
  const d = openDialog({
    title,
    content: (close) => {
      picker = personPicker({ people, allowCreate, exclude });
      const form = h('form', {
        class: 'form', dataset: { form: 'pick-person' },
        on: {
          submit: (e) => {
            e.preventDefault();
            const v = picker.value();
            if (v) close(v);
            else picker.input.focus();
          },
        },
      }, extra ?? null, picker.el);
      return form;
    },
    actions: [
      { label: t('common.cancel'), value: null },
      {
        label: t('common.ok'), primary: true,
        run: () => {
          const v = picker.value();
          if (!v) {
            picker.input.focus();
            return false;
          }
          d.close(v);
          return false;
        },
      },
    ],
  });
  return d.result;
}

/**
 * Gives a cluster (or loose faces) to a person: a new person is created from it
 * (POST /people); an existing one gets the whole cluster in one transaction
 * (POST /faces/clusters/{id}/assign) or the faces one by one. Resolves to the
 * person ({ id, name, … }).
 */
export async function assignToPerson(api, { clusterId = null, faces = [] }, target) {
  if (!target.id) return api.post('/people', { name: target.name, cluster_id: clusterId, faces });
  if (clusterId) {
    const res = await api.post(`/faces/clusters/${clusterId}/assign`, { person_id: target.id });
    if (res.skipped_rejected) toast(t('people.clusters.skippedRejected', { count: res.skipped_rejected }));
    return res.person;
  }
  for (const f of faces) await api.post(`/faces/${f}/assign`, { person_id: target.id });
  return api.get(`/people/${target.id}`);
}

/** Label of a person-link source. */
export function linkSourceLabel(source) {
  return hasKey(`people.links.${source}`) ? t(`people.links.${source}`) : String(source);
}
