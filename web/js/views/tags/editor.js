// Tag editor for a selection of media.
//
//   const changed = await openTagEditor({ api, ids });   // true when something was applied
//
// It reads the selection's explicitly attached tags (GET /media/tags, ≤ 500 ids per
// request) and shows every tag of the selection as a tri-state checkbox: all items
// have it (checked), some (mixed), none (after unchecking). Clicking cycles checked
// → unchecked (→ mixed again, when it was mixed). The typeahead adds tags
// (Unicode-aware matching, Enter creates a missing tag; "A/B" creates a path).
// Apply sends one add_tags and one remove_tags bulk request. Selections beyond
// TRI_STATE_LIMIT skip the read and offer add / remove lists.

import { scope } from '../../core/component.js';
import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { bus } from '../../core/store.js';
import { openDialog } from '../../core/ui/dialog.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { tagInput } from '../organize/pickers.js';
import { invalidateTags, loadTags } from './model.js';
import './strings.js';

/** The bulk limit: every selection a bulk action accepts gets the tri-state view. */
export const TRI_STATE_LIMIT = 10000;
const BATCH = 500;
const CONCURRENCY = 3;

/** Tag counts of the selection, read in batches of BATCH ids (bounded concurrency). */
async function readTags(api, ids, onProgress, signal) {
  const counts = new Map(); // tag id → number of items having it
  const refs = new Map(); // tag id → TagRef
  const batches = [];
  for (let i = 0; i < ids.length; i += BATCH) batches.push(ids.slice(i, i + BATCH));
  let next = 0;
  let done = 0;
  const worker = async () => {
    while (next < batches.length) {
      const batch = batches[next++];
      const res = await api.get('/media/tags', { query: { ids: batch.join(',') }, signal });
      for (const item of res.items ?? []) {
        for (const tg of item.tags ?? []) {
          counts.set(tg.id, (counts.get(tg.id) ?? 0) + 1);
          refs.set(tg.id, tg);
        }
      }
      done += batch.length;
      onProgress(done);
    }
  };
  await Promise.all(Array.from({ length: Math.min(CONCURRENCY, batches.length) }, worker));
  return { counts, refs };
}

/**
 * Opens the editor; resolves true when tags were applied, false/null otherwise.
 * @param {{ api: object, ids: number[] }} o
 */
export async function openTagEditor({ api, ids }) {
  const total = ids.length;
  const triState = total <= TRI_STATE_LIMIT;
  // rows: tag id → { tag, initial: 'all'|'some'|'none', state: same set }
  const rows = new Map();
  let applying = false;

  const d = openDialog({
    title: t('tags.editor.title', { count: total }),
    wide: true,
    content: (close) => {
      const s = scope();
      const status = h('p', { class: 'muted small', role: 'status' });
      const listEl = h('ul', { class: 'tag-editor-list list-plain', 'aria-label': t('tags.editor.listLabel') });
      const hint = h('p', { class: 'muted small' }, triState ? t('tags.editor.hint') : t('tags.editor.hintLarge', { max: TRI_STATE_LIMIT }));

      const label = (st) => (st === 'all' ? t('tags.editor.stateAll') : st === 'some' ? t('tags.editor.stateSome') : t('tags.editor.stateNone'));

      function render() {
        const items = [...rows.values()].sort((a, b) => a.tag.path.localeCompare(b.tag.path));
        listEl.replaceChildren(...items.map((r) => {
          const box = h('input', { type: 'checkbox', checked: r.state === 'all', indeterminate: r.state === 'some', 'aria-describedby': undefined, dataset: { tagId: r.tag.id } });
          const changedMark = r.state !== r.initial;
          box.addEventListener('click', (e) => {
            e.preventDefault();
            // all → none → (some, if it started mixed) → all …
            if (r.state === 'all') r.state = 'none';
            else if (r.state === 'none') r.state = r.initial === 'some' ? 'some' : 'all';
            else r.state = 'all';
            render();
            listEl.querySelector(`input[data-tag-id="${r.tag.id}"]`)?.focus();
          });
          return h('li', { class: ['tag-editor-row', changedMark && 'changed'], dataset: { state: r.state } },
            h('label', { class: 'field-inline' }, box,
              h('span', { class: 'tag-editor-name' }, r.tag.path),
              h('span', { class: 'muted small' }, triState
                ? (r.initial === 'some' ? t('tags.editor.some', { count: r.count, total }) : label(r.initial))
                : '')),
            changedMark ? h('span', { class: 'badge' }, r.state === 'all' ? t('tags.editor.willAdd') : r.state === 'none' ? t('tags.editor.willRemove') : t('tags.editor.unchanged')) : null);
        }));
        if (!items.length) listEl.append(h('li', { class: 'muted' }, t('tags.editor.noTags')));
      }

      const input = s.own(tagInput({
        api,
        allowCreate: true,
        label: t('tags.editor.addLabel'),
        exclude: () => new Set([...rows.values()].filter((r) => r.state === 'all').map((r) => r.tag.id)),
        onPick: (tag) => {
          const r = rows.get(tag.id);
          if (r) r.state = 'all';
          else rows.set(tag.id, { tag, initial: 'none', state: 'all', count: 0 });
          render();
          input.focus();
        },
      }));

      // Large selections: a tag can also be marked for removal from all items.
      const removeInput = triState ? null : s.own(tagInput({
        api,
        allowCreate: false,
        label: t('tags.editor.removeLabel'),
        placeholder: t('tags.editor.removePlaceholder'),
        exclude: () => new Set([...rows.values()].filter((r) => r.state === 'none').map((r) => r.tag.id)),
        onPick: (tag) => {
          rows.set(tag.id, { tag, initial: 'unknown', state: 'none', count: 0 });
          render();
          removeInput.focus();
        },
      }));

      (async () => {
        if (!triState) {
          render();
          return;
        }
        status.textContent = t('tags.editor.reading', { done: 0, total });
        try {
          const [{ counts, refs }, tree] = await Promise.all([
            readTags(api, ids, (n) => { status.textContent = t('tags.editor.reading', { done: n, total }); }, s.signal),
            loadTags(api),
          ]);
          for (const [id, n] of counts) {
            const tag = tree.byId.get(id) ?? refs.get(id);
            const st = n >= total ? 'all' : 'some';
            // A tag the user already picked or changed while this loaded keeps its choice.
            const prev = rows.get(id);
            rows.set(id, { tag, initial: st, state: prev && prev.state !== prev.initial ? prev.state : st, count: n });
          }
          status.textContent = '';
          render();
        } catch (e) {
          if (e?.name === 'AbortError') return;
          status.textContent = t('tags.editor.readFailed');
          toastError(e);
          render();
        }
      })();

      const applyBtn = h('button', { type: 'button', class: 'primary', dataset: { action: 'apply-tags' } }, t('tags.editor.apply'));
      applyBtn.addEventListener('click', async () => {
        if (applying) return;
        const add = [...rows.values()].filter((r) => r.state === 'all' && r.initial !== 'all').map((r) => r.tag.id);
        const remove = [...rows.values()].filter((r) => r.state === 'none' && r.initial !== 'none').map((r) => r.tag.id);
        if (!add.length && !remove.length) {
          close(false);
          return;
        }
        applying = true;
        applyBtn.disabled = true;
        applyBtn.classList.add('busy');
        try {
          if (add.length) await api.post('/media/bulk', { media: ids, op: 'add_tags', args: { tags: add } });
          if (remove.length) await api.post('/media/bulk', { media: ids, op: 'remove_tags', args: { tags: remove } });
          invalidateTags({ counts: true });
          bus.emit('media:changed', { ids });
          toast(t('tags.editor.applied', { count: total }), { type: 'success' });
          close(true);
        } catch (e) {
          toastError(e);
        } finally {
          applying = false;
          applyBtn.disabled = false;
          applyBtn.classList.remove('busy');
        }
      });
      const cancelBtn = h('button', { type: 'button', on: { click: () => close(false) } }, t('common.cancel'));

      return s.component(h('div', { class: 'stack tag-editor' },
        hint,
        h('div', { class: 'field' }, h('span', { class: 'field-label' }, icon('plus'), ' ', t('tags.editor.addLabel')), input.el),
        removeInput ? h('div', { class: 'field' }, h('span', { class: 'field-label' }, t('tags.editor.removeLabel')), removeInput.el) : null,
        status,
        listEl,
        h('div', { class: 'dialog-actions' }, cancelBtn, applyBtn)));
    },
  });
  return d.result;
}
