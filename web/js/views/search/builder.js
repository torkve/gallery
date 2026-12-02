// The saved-search builder: a tree of groups (match all / any / none of …) and rules
// covering every SearchQuery criterion and operator (Shotwell's saved-search
// dialog: text contexts, media type, flagged, modified, rating comparisons, dates;
// plus format, tags, events, people, places, location, import roll, missing file,
// folder, import origin). Nested
// groups go DEPTH_MAX deep.
//
//   const b = createBuilder({ api, root: fromAst(query) });
//   form.append(b.el);  …  toAst(b.root)  /  b.problems()

import { scope as newScope } from '../../core/component.js';
import { h, uid } from '../../core/dom.js';
import { formatDateTime } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { toastError } from '../../core/ui/toast.js';
import { eventLabel, pickEvent, tagInput } from '../organize/pickers.js';
import { folderLabel, loadFolders } from '../folders/model.js';
import { ORIGINS, originLabel, originValue, parseOriginValue } from '../../media/origin.js';
import { loadTags } from '../tags/model.js';
import { CHANGES, CMPS, DATE_CMPS, FORMATS, GROUP_MODES, KINDS, RULE_OPS, TEXT_FIELDS, TEXT_MODES, newGroup, newRule, validate } from './query.js';
import './strings.js';

const DEPTH_MAX = 3;

function select(options, value, onChange, attrs = {}) {
  const s = h('select', attrs, options.map((o) => h('option', { value: String(o.value), selected: String(o.value) === String(value) }, o.label)));
  s.addEventListener('change', () => onChange(s.value));
  return s;
}

const yesNo = () => [{ value: 'true', label: t('search.yes') }, { value: 'false', label: t('search.no') }];

export function createBuilder({ api, root }) {
  const s = newScope();
  const el = h('div', { class: 'search-builder' });
  const names = { tag: new Map(), event: new Map(), person: new Map(), place: new Map(), roll: new Map() };
  let people = null;
  let rolls = null;
  let folders = null;
  let origins = null;
  let showProblems = false;

  // Labels of referenced objects (tags, events, …) are fetched once.
  async function primeNames(node) {
    const want = { tag: new Set(), event: new Set(), place: new Set() };
    const walk = (n) => {
      if (n.type === 'group') n.items.forEach(walk);
      else if (n[n.op] && want[n.op]) want[n.op].add(Number(n[n.op]));
    };
    walk(node);
    try {
      if (want.tag.size) {
        const tree = await loadTags(api);
        for (const id of want.tag) if (tree.byId.has(id)) names.tag.set(id, tree.byId.get(id).path);
      }
      await Promise.all([...want.event].map(async (id) => {
        try {
          names.event.set(id, eventLabel(await api.get(`/events/${id}`, { signal: s.signal })));
        } catch {
          names.event.set(id, `#${id}`);
        }
      }));
      await Promise.all([...want.place].map(async (id) => {
        try {
          const p = await api.get(`/places/${id}`, { signal: s.signal });
          names.place.set(id, placeName(p));
        } catch {
          names.place.set(id, `#${id}`);
        }
      }));
    } catch (e) {
      if (e?.name !== 'AbortError') toastError(e);
    }
    render();
  }

  function placeName(p) {
    return [p.names?.ru && document.documentElement.lang === 'ru' ? p.names.ru : p.name, p.admin1, p.country].filter(Boolean).join(', ');
  }

  async function loadPeople() {
    if (people) return people;
    people = [];
    try {
      for await (const items of api.pages('/people', { query: { limit: 500 }, signal: s.signal })) people.push(...items);
    } catch (e) {
      if (e?.name !== 'AbortError') toastError(e);
    }
    for (const p of people) names.person.set(p.id, p.name);
    return people;
  }

  async function loadRolls() {
    if (rolls) return rolls;
    rolls = [];
    try {
      const page = await api.get('/rolls', { query: { limit: 200 }, signal: s.signal });
      rolls = page.items ?? [];
    } catch (e) {
      if (e?.name !== 'AbortError') toastError(e);
    }
    for (const r of rolls) names.roll.set(r.id, rollLabel(r));
    return rolls;
  }

  /** The phones that uploaded something, fetched once (GET /media/origins). */
  function loadDevices() {
    origins ??= api.get('/media/origins', { signal: s.signal })
      .then((r) => r.origins.filter((o) => o.origin === 'device' && o.device).map((o) => o.device))
      .catch((e) => {
        if (e?.name !== 'AbortError') toastError(e);
        return [];
      });
    return origins;
  }

  /** The folder list, fetched once (every folder rule's select waits for the same request). */
  function loadFolderList() {
    folders ??= loadFolders(api, { signal: s.signal }).catch((e) => {
      if (e?.name !== 'AbortError') toastError(e);
      return [];
    });
    return folders;
  }

  function rollLabel(r) {
    return `${formatDateTime(r.started_at)} · ${t(`search.rollSource.${r.source}`)} · ${t('search.items', { count: r.media_count })}`;
  }

  function ruleEditor(rule, onChange) {
    const set = (k) => (v) => {
      rule[k] = v;
      onChange();
    };
    const setBool = (k) => (v) => {
      rule[k] = v === 'true';
      onChange();
    };
    const a11y = (label) => ({ 'aria-label': label });
    switch (rule.op) {
      case 'text':
        return [
          select(TEXT_FIELDS.map((f) => ({ value: f, label: t(`search.field.${f}`) })), rule.field, set('field'), a11y(t('search.textField'))),
          select(TEXT_MODES.map((m) => ({ value: m, label: t(`search.mode.${m}`) })), rule.mode, (v) => { rule.mode = v; render(); }, a11y(t('search.textMode'))),
          rule.mode === 'is_set' || rule.mode === 'is_not_set' ? null : (() => {
            const input = h('input', { type: 'text', value: rule.value ?? '', 'aria-label': t('search.textValue'), class: 'search-text-value' });
            input.addEventListener('input', () => { rule.value = input.value; });
            return input;
          })(),
        ];
      case 'kind':
        return [select(KINDS.map((k) => ({ value: k, label: t(`search.kind.${k}`) })), rule.kind, set('kind'), a11y(t('search.op.kind')))];
      case 'format':
        return [select(FORMATS.map((f) => ({ value: f, label: f === 'other' ? t('search.format.other') : f.toUpperCase() })), rule.format, set('format'), a11y(t('search.op.format')))];
      case 'flagged':
      case 'modified':
      case 'offline':
      case 'has_location':
        return [select(yesNo(), String(rule.value), setBool('value'), a11y(t(`search.op.${rule.op}`)))];
      case 'folder': {
        // Options are "[root, path]" JSON: paths may hold any character.
        const valueOf = (root, path) => JSON.stringify([Number(root), path]);
        const current = rule.root ? valueOf(rule.root, rule.path ?? '') : '';
        const sel = h('select', { 'aria-label': t('search.op.folder'), dataset: { field: 'folder' } },
          h('option', { value: '' }, t('search.chooseFolder')),
          rule.root ? h('option', { value: current, selected: true }, folderLabel(Number(rule.root), rule.path ?? '')) : null);
        loadFolderList().then((list) => {
          const multiRoot = new Set(list.map((f) => f.root)).size > 1;
          const opts = list.map((f) => h('option', { value: valueOf(f.root, f.path), selected: valueOf(f.root, f.path) === current }, folderLabel(f.root, f.path, { multiRoot })));
          // A folder the search names that holds nothing now stays choosable.
          if (rule.root && !list.some((f) => valueOf(f.root, f.path) === current)) {
            opts.push(h('option', { value: current, selected: true }, folderLabel(Number(rule.root), rule.path ?? '')));
          }
          sel.replaceChildren(h('option', { value: '' }, t('search.chooseFolder')), ...opts);
        });
        sel.addEventListener('change', () => {
          if (!sel.value) {
            rule.root = null;
            rule.path = '';
          } else {
            const [root, path] = JSON.parse(sel.value);
            rule.root = root;
            rule.path = path;
          }
          onChange();
        });
        const rec = h('label', { class: 'field-inline small' },
          h('input', { type: 'checkbox', checked: !!rule.recursive, dataset: { field: 'recursive' }, on: { change: (e) => { rule.recursive = e.target.checked; onChange(); } } }),
          h('span', null, t('search.subfolders')));
        return [sel, rec];
      }
      case 'origin': {
        // Every origin, "Phones" for any phone, then each phone that uploaded something.
        const current = originValue(rule.origin, rule.device);
        const deviceOption = (d) => h('option', { value: originValue('device', d.id), selected: originValue('device', d.id) === current }, originLabel('device', d));
        const base = () => ORIGINS.map((o) => h('option', { value: o, selected: o === current }, o === 'device' ? t('media.origin.device') : originLabel(o)));
        const unknown = () => (rule.device != null ? deviceOption({ id: rule.device, name: `#${rule.device}`, revoked: false }) : null);
        const sel = h('select', { 'aria-label': t('search.op.origin'), dataset: { field: 'origin' } }, base(), unknown());
        loadDevices().then((devices) => {
          // A phone the search names that uploaded nothing visible now stays choosable.
          const known = devices.some((d) => d.id === rule.device);
          sel.replaceChildren(...base(), ...devices.map(deviceOption), known ? null : unknown());
        });
        sel.addEventListener('change', () => {
          const v = parseOriginValue(sel.value);
          rule.origin = v.origin ?? 'shotwell';
          rule.device = v.origin_device ?? null;
          onChange();
        });
        return [sel];
      }
      case 'modified_by':
        return [
          select(CHANGES.map((c) => ({ value: c, label: t(`search.change.${c}`) })), rule.change, set('change'), a11y(t('search.op.modified_by'))),
          select(yesNo(), String(rule.value), setBool('value'), { ...a11y(t('search.op.modified_by')), dataset: { field: 'value' } }),
        ];
      case 'rating':
        return [
          select(CMPS.map((c) => ({ value: c, label: t(`search.cmp.${c}`) })), rule.cmp, set('cmp'), a11y(t('search.ratingCmp'))),
          select([-1, 0, 1, 2, 3, 4, 5].map((v) => ({ value: v, label: t(`search.rating.${v < 0 ? 'rejected' : v}`) })), rule.value, (v) => { rule.value = Number(v); onChange(); }, a11y(t('search.op.rating'))),
        ];
      case 'taken': {
        const out = [select(DATE_CMPS.map((c) => ({ value: c, label: t(`search.dateCmp.${c}`) })), rule.cmp, (v) => { rule.cmp = v; render(); }, a11y(t('search.op.taken')))];
        if (rule.cmp !== 'unset') {
          const d = h('input', { type: 'date', value: rule.date ?? '', 'aria-label': t('search.date'), dataset: { field: 'date' } });
          d.addEventListener('change', () => { rule.date = d.value || null; onChange(); });
          out.push(d);
        }
        if (rule.cmp === 'between') {
          const u = h('input', { type: 'date', value: rule.until ?? '', 'aria-label': t('search.until'), dataset: { field: 'until' } });
          u.addEventListener('change', () => { rule.until = u.value || null; onChange(); });
          out.push(h('span', { class: 'muted' }, t('search.and')), u);
        }
        return out;
      }
      case 'tag': {
        const chosen = rule.tag ? h('span', { class: 'tag-chip' }, names.tag.get(Number(rule.tag)) ?? `#${rule.tag}`) : null;
        const ti = tagInput({ api, onPick: (tag) => { rule.tag = tag.id; names.tag.set(tag.id, tag.path); render(); }, label: t('search.op.tag'), placeholder: rule.tag ? t('search.changeTag') : t('search.chooseTag') });
        ruleScope.add(() => ti.destroy());
        const desc = h('label', { class: 'field-inline small' },
          h('input', { type: 'checkbox', checked: rule.descendants !== false, on: { change: (e) => { rule.descendants = e.target.checked; onChange(); } } }),
          h('span', null, t('search.descendants')));
        return [chosen, ti.el, desc];
      }
      case 'event': {
        const label = rule.event ? (names.event.get(Number(rule.event)) ?? `#${rule.event}`) : t('search.chooseEvent');
        const btn = h('button', { type: 'button', class: 'small', dataset: { action: 'choose-event' } }, label);
        btn.addEventListener('click', async () => {
          const c = await pickEvent({ api, title: t('search.chooseEvent') });
          if (c && !c.create) {
            rule.event = c.id;
            names.event.set(c.id, eventLabel(c.event ?? c));
            render();
          }
        });
        return [btn];
      }
      case 'person': {
        const sel = h('select', { 'aria-label': t('search.op.person') }, h('option', { value: '' }, t('search.choosePerson')));
        loadPeople().then((list) => {
          sel.replaceChildren(h('option', { value: '' }, t('search.choosePerson')), ...list.map((p) => h('option', { value: String(p.id), selected: Number(rule.person) === p.id }, p.name)));
          if (rule.person && !list.some((p) => p.id === Number(rule.person))) sel.append(h('option', { value: String(rule.person), selected: true }, `#${rule.person}`));
        });
        sel.addEventListener('change', () => { rule.person = sel.value ? Number(sel.value) : null; onChange(); });
        return [sel];
      }
      case 'place': {
        const current = rule.place ? h('span', { class: 'tag-chip' }, names.place.get(Number(rule.place)) ?? `#${rule.place}`) : null;
        const listId = uid('places');
        const input = h('input', { type: 'search', placeholder: t('search.placeSearch'), 'aria-label': t('search.placeSearch'), 'aria-controls': listId });
        const list = h('ul', { id: listId, class: 'place-results list-plain' });
        let timer = null;
        let gen = 0; // answers for an older text are dropped
        input.addEventListener('input', () => {
          clearTimeout(timer);
          const mine = ++gen;
          timer = setTimeout(async () => {
            const q = input.value.trim();
            if (!q) {
              list.replaceChildren();
              return;
            }
            try {
              const page = await api.get('/places', { query: { q, limit: 10 }, signal: ruleScope.signal });
              if (mine !== gen) return;
              list.replaceChildren(...(page.items ?? []).map((p) => h('li', null, h('button', {
                type: 'button', class: 'link-button small',
                on: { click: () => { rule.place = p.id; names.place.set(p.id, placeName(p)); render(); } },
              }, placeName(p)))));
            } catch (e) {
              toastError(e);
            }
          }, 250);
        });
        ruleScope.add(() => clearTimeout(timer));
        return [current, h('div', { class: 'stack-tight' }, input, list)];
      }
      case 'within': {
        const parts = String(rule.bbox ?? '').split(',');
        const labels = ['search.bbox.minLon', 'search.bbox.minLat', 'search.bbox.maxLon', 'search.bbox.maxLat'];
        const inputs = labels.map((l, i) => h('input', { type: 'number', step: 'any', min: i % 2 ? -90 : -180, max: i % 2 ? 90 : 180, value: parts[i] ?? '', 'aria-label': t(l), placeholder: t(l), class: 'bbox-input' }));
        for (const inp of inputs) inp.addEventListener('input', () => { rule.bbox = inputs.map((x) => x.value.trim()).join(','); });
        return inputs;
      }
      case 'roll': {
        const sel = h('select', { 'aria-label': t('search.op.roll') }, h('option', { value: '' }, t('search.chooseRoll')));
        loadRolls().then((list) => {
          sel.replaceChildren(h('option', { value: '' }, t('search.chooseRoll')), ...list.map((r) => h('option', { value: String(r.id), selected: Number(rule.roll) === r.id }, rollLabel(r))));
        });
        sel.addEventListener('change', () => { rule.roll = sel.value ? Number(sel.value) : null; onChange(); });
        return [sel];
      }
      default:
        return [];
    }
  }

  let ruleScope = s.child();
  let problemKeys = new Set();

  function groupEl(group, depth, parent) {
    const header = h('div', { class: 'search-group-head row' },
      h('label', null, t('search.match'), ' ',
        select(GROUP_MODES.map((m) => ({ value: m, label: t(`search.mode.group.${m}`) })), group.mode, (v) => { group.mode = v; }, { 'aria-label': t('search.groupMode'), dataset: { field: 'group-mode' } }),
        ' ', t('search.ofTheFollowing')),
      parent ? h('button', { type: 'button', class: 'icon-button', 'aria-label': t('search.removeGroup'), title: t('search.removeGroup'), on: { click: () => { parent.items = parent.items.filter((x) => x !== group); focusNext = { key: parent.key, sel: '[data-action="add-rule"]' }; render(); } } }, icon('close')) : null);
    const items = h('ol', { class: 'search-rules list-plain' }, group.items.map((it) => (it.type === 'group'
      ? h('li', { class: 'search-subgroup' }, groupEl(it, depth + 1, group))
      : ruleRow(it, group))));
    const addRule = h('button', { type: 'button', class: 'small', dataset: { action: 'add-rule' }, on: { click: () => { const r = newRule('text'); group.items.push(r); focusNext = { key: r.key, sel: '[data-field="op"]' }; render(); } } }, icon('plus'), h('span', null, t('search.addRule')));
    const addGroup = depth < DEPTH_MAX ? h('button', { type: 'button', class: 'small', dataset: { action: 'add-group' }, on: { click: () => { const g = newGroup('any', [newRule('text')]); group.items.push(g); focusNext = { key: g.key, sel: '[data-field="group-mode"]' }; render(); } } }, icon('plus'), h('span', null, t('search.addGroup'))) : null;
    const emptyNote = group.items.length ? null : h('p', { class: 'muted small' }, group.mode === 'any' ? t('search.emptyAny') : t('search.emptyAll'));
    return h('fieldset', { class: ['search-group', `depth-${depth}`], dataset: { mode: group.mode, nodeKey: group.key } }, h('legend', { class: 'visually-hidden' }, t('search.groupLegend')), header, items, emptyNote, h('div', { class: 'row' }, addRule, addGroup));
  }

  function ruleRow(rule, group) {
    const opSel = select(RULE_OPS.map((op) => ({ value: op, label: t(`search.op.${op}`) })), rule.op, (v) => {
      const fresh = newRule(v);
      Object.keys(rule).forEach((k) => { if (k !== 'key') delete rule[k]; });
      Object.assign(rule, fresh, { key: rule.key });
      render();
    }, { 'aria-label': t('search.criterion'), dataset: { field: 'op' } });
    const remove = h('button', { type: 'button', class: 'icon-button', 'aria-label': t('search.removeRule'), title: t('search.removeRule'), on: { click: () => { group.items = group.items.filter((x) => x !== rule); focusNext = { key: group.key, sel: '[data-action="add-rule"]' }; render(); } } }, icon('close'));
    const bad = showProblems && problemKeys.has(rule.key);
    return h('li', { class: ['search-rule', bad && 'invalid'], dataset: { op: rule.op, nodeKey: rule.key } },
      h('div', { class: 'row search-rule-fields' }, opSel, ruleEditor(rule, () => { if (showProblems) recheck(); }), remove),
      bad ? h('p', { class: 'form-error small' }, t('search.ruleIncomplete')) : null);
  }

  function recheck() {
    const before = problemKeys;
    problemKeys = new Set(validate(root).map((p) => p.key));
    if (before.size !== problemKeys.size || [...before].some((k) => !problemKeys.has(k))) render();
  }

  // Re-rendering replaces the controls: keep keyboard focus on the same control
  // (same rule/group and the same field), or on the target set by an action.
  let focusNext = null; // { key, sel }
  function focusTarget() {
    const a = document.activeElement;
    if (!(a instanceof Element) || !el.contains(a)) return null;
    const holder = a.closest('[data-node-key]');
    if (!holder) return null;
    const sel = a.dataset.action ? `[data-action="${a.dataset.action}"]`
      : a.dataset.field ? `[data-field="${a.dataset.field}"]`
        : a.getAttribute('aria-label') ? `[aria-label="${CSS.escape(a.getAttribute('aria-label'))}"]` : null;
    return sel ? { key: holder.dataset.nodeKey, sel } : null;
  }

  function render() {
    const keep = focusNext ?? focusTarget();
    focusNext = null;
    ruleScope.dispose();
    ruleScope = s.child();
    if (showProblems) problemKeys = new Set(validate(root).map((p) => p.key));
    el.replaceChildren(groupEl(root, 0, null));
    if (keep) {
      const holder = el.querySelector(`[data-node-key="${keep.key}"]`);
      // The control of this very node, not of a nested group.
      const target = holder && [...holder.querySelectorAll(keep.sel)].find((x) => x.closest('[data-node-key]') === holder);
      if (target) target.focus();
    }
  }

  render();
  primeNames(root);

  return s.component(el, {
    get root() {
      return root;
    },
    /** Validation problems; marks the incomplete rules in the UI. */
    problems() {
      showProblems = true;
      const p = validate(root);
      render();
      return p;
    },
  });
}
