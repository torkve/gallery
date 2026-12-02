// The ad-hoc search bar: free text plus filter chips (kind, rating at least / at
// most / exactly, flagged, date range, tag, event, person, with or without a
// location, has edits, not in an event, import origin; for administrators: hidden
// items). The
// filters live in the URL (query.js); onChange gets the new filters.

import { scope as newScope } from '../../core/component.js';
import { h } from '../../core/dom.js';
import { formatDate } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { hasRole } from '../../core/session.js';
import { openDialog } from '../../core/ui/dialog.js';
import { field } from '../../core/ui/form.js';
import { menuButton } from '../../core/ui/menu.js';
import { toast } from '../../core/ui/toast.js';
import { eventLabel, pickEvent, tagInput } from '../organize/pickers.js';
import { loadTags } from '../tags/model.js';
import { ORIGINS, originLabel, originValue, parseOriginValue } from '../../media/origin.js';
import { HIDDEN_MODES, adhocToAst } from './query.js';
import './strings.js';

/** Opens the builder for the current filters plus an extra criterion. */
export function builderUrl(filters, extra) {
  const ast = adhocToAst(filters);
  if (extra) ast.of.push(extra);
  return `/searches/new?ast=${encodeURIComponent(JSON.stringify(ast))}`;
}

function valueDialog(title, build) {
  let result;
  const d = openDialog({
    title,
    content: (close) => {
      const { el, read, destroy } = build(close);
      result = read;
      return { el: h('form', { class: 'form', on: { submit: (e) => { e.preventDefault(); close('ok'); } } }, el), destroy: destroy ?? (() => {}) };
    },
    actions: [
      { label: t('common.cancel'), value: null },
      { label: t('common.ok'), primary: true, value: 'ok' },
    ],
  });
  return d.result.then((v) => (v === 'ok' ? result() : undefined));
}

/**
 * @param {{ api, filters: object, onChange: (filters) => void, navigate: (to) => void }} o
 */
export function createAdhocBar({ api, filters, onChange, navigate }) {
  const s = newScope();
  let f = { ...filters };
  const names = { tag: new Map(), event: new Map(), person: new Map(), device: new Map() };
  const input = h('input', { type: 'search', class: 'adhoc-text', value: f.q ?? '', placeholder: t('search.adhoc.placeholder'), 'aria-label': t('search.adhoc.label'), dataset: { testid: 'adhoc-text' } });
  const chips = h('ul', { class: 'adhoc-chips list-plain', 'aria-label': t('search.adhoc.filters') });
  const commit = (next) => {
    f = next;
    renderChips();
    onChange({ ...f });
  };
  let timer = null;
  s.listen(input, 'input', () => {
    clearTimeout(timer);
    timer = setTimeout(() => {
      const q = input.value.trim();
      const next = { ...f };
      if (q) next.q = q;
      else delete next.q;
      if ((next.q ?? '') !== (f.q ?? '')) commit(next);
    }, 350);
  });
  s.listen(input, 'keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      clearTimeout(timer);
      const q = input.value.trim();
      const next = { ...f };
      if (q) next.q = q;
      else delete next.q;
      commit(next);
    }
  });
  s.add(() => clearTimeout(timer));

  async function label(k) {
    switch (k) {
      case 'kind': return t('search.chip.kind', { v: t(`search.kind.${f.kind}`) });
      case 'rating': return t('search.chip.rating', { v: t(`search.rating.${f.rating < 0 ? 'rejected' : f.rating}`) });
      case 'flagged': return f.flagged ? t('search.chip.flagged') : t('search.chip.unflagged');
      case 'from': return t('search.chip.from', { v: formatDate(`${f.from}T12:00:00`) });
      case 'to': return t('search.chip.to', { v: formatDate(`${f.to}T12:00:00`) });
      case 'rmax': return t('search.chip.rmax', { v: t(`search.rating.${f.rmax < 0 ? 'rejected' : f.rmax}`) });
      case 'loc': return f.loc ? t('search.chip.loc') : t('search.chip.noLoc');
      case 'edits': return t('search.chip.edits');
      case 'noevent': return t('search.chip.noEvent');
      case 'hidden': return t(`search.chip.hidden.${f.hidden}`);
      case 'origin': {
        const o = parseOriginValue(f.origin);
        if (!o.origin_device) return t('search.chip.origin', { v: o.origin === 'device' ? t('media.origin.device') : originLabel(o.origin) });
        if (!names.device.has(o.origin_device)) {
          try {
            for (const r of (await api.get('/media/origins', { signal: s.signal })).origins) if (r.device) names.device.set(r.device.id, r.device);
          } catch {
            // "phone #id" says enough
          }
        }
        const d = names.device.get(o.origin_device) ?? { name: `#${o.origin_device}`, revoked: false };
        return t('search.chip.origin', { v: originLabel('device', d) });
      }
      case 'tag': {
        if (!names.tag.has(f.tag)) {
          try {
            const tree = await loadTags(api);
            names.tag.set(f.tag, tree.byId.get(f.tag)?.path ?? `#${f.tag}`);
          } catch {
            names.tag.set(f.tag, `#${f.tag}`);
          }
        }
        return t('search.chip.tag', { v: names.tag.get(f.tag) });
      }
      case 'event': {
        if (!names.event.has(f.event)) {
          try {
            names.event.set(f.event, eventLabel(await api.get(`/events/${f.event}`, { signal: s.signal })));
          } catch {
            names.event.set(f.event, `#${f.event}`);
          }
        }
        return t('search.chip.event', { v: names.event.get(f.event) });
      }
      case 'person': {
        if (!names.person.has(f.person)) {
          try {
            names.person.set(f.person, (await api.get(`/people/${f.person}`, { signal: s.signal })).name);
          } catch {
            names.person.set(f.person, `#${f.person}`);
          }
        }
        return t('search.chip.person', { v: names.person.get(f.person) });
      }
      default: return k;
    }
  }

  let renderGen = 0;
  async function renderChips() {
    const gen = ++renderGen;
    const keys = ['kind', 'rating', 'rmax', 'flagged', 'from', 'to', 'tag', 'event', 'noevent', 'person', 'loc', 'edits', 'origin', 'hidden'].filter((k) => f[k] !== undefined);
    const labels = await Promise.all(keys.map(label));
    if (gen !== renderGen) return;
    chips.replaceChildren(...keys.map((k, i) => h('li', { class: 'adhoc-chip', dataset: { filter: k } },
      h('span', null, labels[i]),
      h('button', {
        type: 'button', class: 'icon-button', 'aria-label': t('search.chip.remove', { name: labels[i] }), title: t('search.chip.remove', { name: labels[i] }),
        on: { click: () => { const next = { ...f }; delete next[k]; commit(next); } },
      }, icon('close')))));
  }

  // Keys that exclude each other: setting one drops the other.
  const EXCLUSIVE = { event: 'noevent', noevent: 'event' };
  const setKey = (k, v) => {
    if (v === undefined) return;
    const next = { ...f };
    if (v === null) delete next[k];
    else {
      next[k] = v;
      if (EXCLUSIVE[k]) delete next[EXCLUSIVE[k]];
    }
    commit(next);
  };
  const ratingDialog = (title, value) => valueDialog(title, () => {
    const fl = field({ label: title, name: 'rating', type: 'select', value, options: [-1, 0, 1, 2, 3, 4, 5].map((v) => ({ value: String(v), label: t(`search.rating.${v < 0 ? 'rejected' : v}`) })) });
    return { el: fl.el, read: () => Number(fl.input.value) };
  });

  const addMenu = menuButton({
    label: t('search.adhoc.add'),
    text: true,
    class: 'adhoc-add',
    items: () => [
      { label: t('search.op.kind'), run: async () => setKey('kind', await valueDialog(t('search.op.kind'), () => {
        const fl = field({ label: t('search.op.kind'), name: 'kind', type: 'select', value: f.kind ?? 'photo', options: ['photo', 'video', 'raw'].map((k) => ({ value: k, label: t(`search.kind.${k}`) })) });
        return { el: fl.el, read: () => fl.input.value };
      })) },
      { label: t('search.adhoc.ratingMin'), run: async () => setKey('rating', await ratingDialog(t('search.adhoc.ratingMin'), f.rating ?? 3)) },
      { label: t('search.adhoc.ratingAtMost'), run: async () => setKey('rmax', await ratingDialog(t('search.adhoc.ratingAtMost'), f.rmax ?? 2)) },
      { label: t('search.adhoc.ratingExactly'), run: async () => {
        const v = await ratingDialog(t('search.adhoc.ratingExactly'), f.rating ?? 3);
        if (v !== undefined) commit({ ...f, rating: v, rmax: v });
      } },
      { label: t('search.chip.flagged'), run: () => setKey('flagged', true) },
      { label: t('search.chip.unflagged'), run: () => setKey('flagged', false) },
      { label: t('search.adhoc.dates'), run: async () => {
        const v = await valueDialog(t('search.adhoc.dates'), () => {
          const a = field({ label: t('search.adhoc.fromDate'), name: 'from', type: 'date', value: f.from ?? '' });
          const b = field({ label: t('search.adhoc.toDate'), name: 'to', type: 'date', value: f.to ?? '' });
          return { el: h('div', { class: 'stack' }, a.el, b.el), read: () => ({ from: a.input.value || null, to: b.input.value || null }) };
        });
        if (!v) return;
        const next = { ...f };
        for (const k of ['from', 'to']) {
          if (v[k]) next[k] = v[k];
          else delete next[k];
        }
        if (next.from && next.to && next.to < next.from) [next.from, next.to] = [next.to, next.from];
        commit(next);
      } },
      { label: t('search.op.tag'), run: async () => setKey('tag', await valueDialog(t('search.op.tag'), (close) => {
        let picked = f.tag ?? null;
        const ti = tagInput({ api, onPick: (tag) => { picked = tag.id; names.tag.set(tag.id, tag.path); close('ok'); }, label: t('search.op.tag') });
        return { el: ti.el, read: () => picked ?? undefined, destroy: () => ti.destroy() };
      })) },
      { label: t('search.op.event'), run: async () => {
        const c = await pickEvent({ api, title: t('search.chooseEvent') });
        if (c && !c.create) {
          names.event.set(c.id, eventLabel(c.event ?? c));
          setKey('event', c.id);
        }
      } },
      { label: t('search.op.person'), run: async () => {
        const people = [];
        try {
          for await (const items of api.pages('/people', { query: { limit: 500 }, signal: s.signal })) people.push(...items);
        } catch {
          // an empty list says enough
        }
        const v = await valueDialog(t('search.op.person'), () => {
          const fl = field({ label: t('search.op.person'), name: 'person', type: 'select', value: f.person ?? '', options: people.map((p) => ({ value: String(p.id), label: p.name })) });
          return { el: people.length ? fl.el : h('p', { class: 'muted' }, t('search.adhoc.noPeople')), read: () => (fl.input.value ? Number(fl.input.value) : undefined) };
        });
        if (v) {
          names.person.set(v, people.find((p) => p.id === v)?.name ?? `#${v}`);
          setKey('person', v);
        }
      } },
      { label: t('search.adhoc.noEvent'), run: () => setKey('noevent', true) },
      { label: t('search.chip.loc'), run: () => setKey('loc', true) },
      { label: t('search.adhoc.noLocation'), run: () => setKey('loc', false) },
      { label: t('search.adhoc.hasEdits'), run: () => setKey('edits', true) },
      { label: t('search.op.origin'), run: async () => {
        let devices = [];
        try {
          devices = (await api.get('/media/origins', { signal: s.signal })).origins.filter((o) => o.origin === 'device' && o.device).map((o) => o.device);
        } catch {
          // the origins without phones say enough
        }
        for (const d of devices) names.device.set(d.id, d);
        const options = [
          ...ORIGINS.map((o) => ({ value: o, label: o === 'device' ? t('media.origin.device') : originLabel(o) })),
          ...devices.map((d) => ({ value: originValue('device', d.id), label: originLabel('device', d) })),
        ];
        setKey('origin', await valueDialog(t('search.op.origin'), () => {
          const fl = field({ label: t('search.op.origin'), name: 'origin', type: 'select', value: f.origin ?? 'shotwell', options });
          return { el: fl.el, read: () => fl.input.value || undefined };
        }));
      } },
      // Hidden items exist only for administrators.
      ...(hasRole('admin') ? HIDDEN_MODES.map((v) => ({ label: t(`search.chip.hidden.${v}`), run: () => setKey('hidden', v) })) : []),
    ],
  });
  addMenu.dataset.testid = 'adhoc-add';

  // A saved search has no hidden-items filter (it is shared; hidden items are not).
  const saveAdhoc = () => {
    if (f.hidden) toast(t('search.adhoc.hiddenNotSaved'));
    navigate(builderUrl(f));
  };
  const save = hasRole('editor') ? h('button', { type: 'button', class: 'small', dataset: { action: 'save-adhoc' }, on: { click: saveAdhoc } }, t('search.adhoc.save')) : null;
  const clearBtn = h('button', { type: 'button', class: 'small', on: { click: () => { input.value = ''; commit({}); } } }, t('search.adhoc.clear'));

  renderChips();
  const el = h('div', { class: 'adhoc-bar card', role: 'search' },
    h('div', { class: 'row adhoc-row' }, icon('search'), input, addMenu),
    h('div', { class: 'row adhoc-row' }, chips, h('span', { class: 'spacer' }), clearBtn, save));

  return s.component(el, {
    /** Replaces the filters shown (URL changed by Back/Forward). */
    set(next) {
      f = { ...next };
      if (document.activeElement !== input) input.value = f.q ?? '';
      renderChips();
    },
    focus: () => input.focus(),
  });
}
