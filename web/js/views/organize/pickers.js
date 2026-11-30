// Pickers shared by the 8c views: a tag typeahead (combobox), an event picker
// dialog, and the event label/date-range helpers.
//
//   const ti = tagInput({ api, onPick: (tag) => …, allowCreate: true });
//   parent.append(ti.el); … ti.destroy();
//   const choice = await pickEvent({ api, title: t('events.pick.title'), allowNew: true });
//     // → { id, name } | { create: true, name } | null

import { scope } from '../../core/component.js';
import { h, uid, focus } from '../../core/dom.js';
import { formatDate } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { bus } from '../../core/store.js';
import { openDialog } from '../../core/ui/dialog.js';
import { toastError } from '../../core/ui/toast.js';
import { foldKey, invalidateTags, loadTags, matchTags, pathSegments } from '../tags/model.js';
import './strings.js';

/** "17 May 2024" or "17 – 19 May 2024" for an event (null → ""). */
export function eventDateRange(ev) {
  if (!ev?.start) return '';
  const a = formatDate(ev.start);
  const b = ev.end ? formatDate(ev.end) : a;
  return a === b ? a : `${a} – ${b}`;
}

/** The display name of an event: its name, or its date range when unnamed. */
export function eventLabel(ev) {
  if (ev?.name) return ev.name;
  const r = eventDateRange(ev);
  return r || t('events.unnamed');
}

/**
 * Creates (or finds) a tag from typed text. "A/B/C" is a path; with `parent` a
 * plain name is created under it. Returns the TagInfo.
 */
export async function createTagFromText(api, text, parent = null) {
  const segs = pathSegments(text);
  if (!segs.length) throw new Error('empty tag');
  const body = parent ? { path: `${parent.path}/${segs.join('/')}` } : segs.length > 1 ? { path: segs.join('/') } : { name: segs[0] };
  const tag = await api.post('/tags', body);
  invalidateTags({ created: tag.id });
  return tag;
}

/**
 * A tag typeahead (ARIA combobox). Unicode-aware matching over the whole tree;
 * Enter picks the highlighted suggestion, or creates the typed tag (paths allowed)
 * when nothing matches exactly and `allowCreate` is set.
 *
 * @param {object} o
 * @param {object} o.api
 * @param {(tag: object) => any} o.onPick
 * @param {boolean} [o.allowCreate=false]
 * @param {() => Set<number>} [o.exclude]  tag ids not to suggest
 * @param {string} [o.placeholder]
 * @param {string} [o.label]  accessible name
 */
export function tagInput({ api, onPick, allowCreate = false, exclude, placeholder, label }) {
  const s = scope();
  const listId = uid('tag-suggest');
  const input = h('input', {
    type: 'text',
    class: 'tag-input-field',
    role: 'combobox',
    'aria-autocomplete': 'list',
    'aria-expanded': 'false',
    'aria-controls': listId,
    'aria-label': label ?? t('tags.input.label'),
    placeholder: placeholder ?? (allowCreate ? t('tags.input.placeholderCreate') : t('tags.input.placeholder')),
    autocomplete: 'off',
    spellcheck: 'false',
    dataset: { testid: 'tag-input' },
  });
  const list = h('ul', { id: listId, class: 'tag-suggest', role: 'listbox', hidden: true });
  const el = h('div', { class: 'tag-input' }, input, list);
  let options = []; // [{ kind: 'tag'|'create', tag?, text? }]
  let active = -1;
  let tree = null;
  let busy = false;

  const ensureTree = async () => {
    if (!tree) tree = await loadTags(api);
    return tree;
  };

  function close() {
    list.hidden = true;
    input.setAttribute('aria-expanded', 'false');
    input.removeAttribute('aria-activedescendant');
    active = -1;
  }

  function setActive(i) {
    active = i;
    [...list.children].forEach((li, j) => li.setAttribute('aria-selected', String(j === i)));
    const li = list.children[i];
    if (li) {
      input.setAttribute('aria-activedescendant', li.id);
      li.scrollIntoView({ block: 'nearest' });
    } else {
      input.removeAttribute('aria-activedescendant');
    }
  }

  async function refresh() {
    const text = input.value;
    if (!text.trim()) {
      options = [];
      list.replaceChildren();
      close();
      return;
    }
    let tr;
    try {
      tr = await ensureTree();
    } catch (e) {
      toastError(e);
      return;
    }
    if (input.value !== text) return; // typed on meanwhile
    const ex = exclude?.() ?? new Set();
    const matches = matchTags(tr, text, 8, { exclude: ex });
    options = matches.map((tag) => ({ kind: 'tag', tag }));
    const folded = foldKey(pathSegments(text).join('/'));
    const exact = tr.keyed.some((k) => k.path === folded || (k.name === folded && !text.includes('/')));
    if (allowCreate && !exact && pathSegments(text).length) options.push({ kind: 'create', text: pathSegments(text).join('/') });
    list.replaceChildren(...options.map((o, i) => h('li', {
      id: `${listId}-${i}`,
      role: 'option',
      class: ['tag-suggest-item', o.kind === 'create' && 'tag-suggest-create'],
      'aria-selected': 'false',
      on: {
        pointerdown: (e) => e.preventDefault(), // keep focus in the input
        click: () => choose(i),
      },
    }, o.kind === 'tag'
      ? [h('span', { class: 'tag-suggest-name' }, o.tag.name), o.tag.path !== o.tag.name ? h('span', { class: 'tag-suggest-path muted small' }, o.tag.path) : null]
      : t('tags.input.create', { name: o.text }))));
    if (options.length) {
      list.hidden = false;
      input.setAttribute('aria-expanded', 'true');
      setActive(0);
    } else {
      close();
    }
  }

  async function choose(i) {
    const o = options[i];
    if (!o || busy) return;
    busy = true;
    try {
      const tag = o.kind === 'tag' ? o.tag : await createTagFromText(api, o.text);
      if (o.kind === 'create') tree = null;
      input.value = '';
      options = [];
      list.replaceChildren();
      close();
      await onPick(tag);
    } catch (e) {
      toastError(e);
    } finally {
      busy = false;
    }
  }

  s.listen(input, 'input', () => {
    refresh();
  });
  s.listen(input, 'keydown', (e) => {
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      if (list.hidden) refresh();
      else setActive(Math.min(options.length - 1, active + 1));
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      setActive(Math.max(0, active - 1));
    } else if (e.key === 'Enter') {
      e.preventDefault();
      if (!list.hidden && active >= 0) choose(active);
      else if (input.value.trim()) refresh().then(() => {
        if (!list.hidden && options.length) choose(Math.max(0, active));
      });
    } else if (e.key === 'Escape' && !list.hidden) {
      e.preventDefault();
      e.stopPropagation();
      close();
    }
  });
  s.listen(input, 'blur', () => setTimeout(close, 120));
  // A tag created or renamed elsewhere: rebuild suggestions from a fresh tree.
  s.add(bus.on('tags:changed', () => {
    tree = null;
  }));

  return s.component(el, {
    input,
    focus: () => focus(input),
  });
}

/**
 * Asks for an event: search by name, pick one, or (with allowNew) type a name for
 * a new one. Resolves { id, name, event } | { create: true, name } | null.
 */
export function pickEvent({ api, title, allowNew = false, exclude = [] }) {
  let chosen = null;
  const d = openDialog({
    title,
    wide: false,
    content: (close) => {
      const s = scope();
      const listId = uid('ev-pick');
      const search = h('input', { type: 'search', class: 'event-pick-search', placeholder: t('events.pick.search'), 'aria-label': t('events.pick.search'), 'aria-controls': listId, autocomplete: 'off', dataset: { testid: 'event-pick-search' } });
      const list = h('ul', { id: listId, class: 'event-pick-list list-plain', role: 'listbox', 'aria-label': title });
      const status = h('p', { class: 'muted small', role: 'status' });
      const newName = allowNew ? h('input', { type: 'text', name: 'newEvent', placeholder: t('events.pick.newPlaceholder'), 'aria-label': t('events.pick.newLabel'), dataset: { testid: 'event-pick-new' } }) : null;
      let gen = 0;
      const load = async () => {
        const mine = ++gen;
        status.textContent = t('common.loading');
        try {
          const page = await api.get('/events', { query: { q: search.value.trim() || undefined, limit: 50 }, signal: s.signal });
          if (mine !== gen) return;
          const items = (page.items ?? []).filter((ev) => !exclude.includes(ev.id));
          list.replaceChildren(...items.map((ev) => h('li', { role: 'presentation' },
            h('button', {
              type: 'button', role: 'option', class: 'event-pick-item', dataset: { eventId: ev.id },
              on: { click: () => { chosen = { id: ev.id, name: ev.name, event: ev }; close('pick'); } },
            }, h('span', { class: 'event-pick-name' }, eventLabel(ev)),
            h('span', { class: 'muted small' }, [eventDateRange(ev), t('events.count.items', { count: ev.media_count })].filter(Boolean).join(' · '))))));
          status.textContent = items.length ? '' : t('events.pick.none');
        } catch (e) {
          if (e?.name !== 'AbortError') status.textContent = '';
          toastError(e);
        }
      };
      let timer = null;
      s.listen(search, 'input', () => {
        clearTimeout(timer);
        timer = setTimeout(load, 200);
      });
      s.add(() => clearTimeout(timer));
      load();
      const createRow = allowNew ? h('form', {
        class: 'row event-pick-new',
        on: {
          submit: (e) => {
            e.preventDefault();
            chosen = { create: true, name: newName.value.trim() };
            close('new');
          },
        },
      }, newName, h('button', { type: 'submit', class: 'primary' }, t('events.pick.createButton'))) : null;
      return s.component(h('div', { class: 'stack event-pick' }, search, status, list, createRow));
    },
    actions: [{ label: t('common.cancel'), value: null }],
  });
  return d.result.then(() => chosen);
}
