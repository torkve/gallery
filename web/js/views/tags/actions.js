// Tag operations shared by the tag tree and the tag view: create (name, nested
// path), rename, re-parent (dialog; the tree also drags), merge, delete subtree.
// Each resolves to the server's answer (null when cancelled) and invalidates the
// cached tree (`tags:changed`).

import { scope } from '../../core/component.js';
import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { bus } from '../../core/store.js';
import { confirmDialog, openDialog, promptDialog } from '../../core/ui/dialog.js';
import { toast } from '../../core/ui/toast.js';
import { createTagFromText } from '../organize/pickers.js';
import { foldKey, invalidateTags, loadTags, matchTags, pathSegments } from './model.js';
import './strings.js';

/** Asks for a name or path and creates the tag (under `parent` when given). */
export async function createTag(api, parent = null) {
  const text = await promptDialog({
    title: parent ? t('tags.create.childTitle', { name: parent.path }) : t('tags.create.title'),
    label: t('tags.create.label'),
    hint: t('tags.create.hint'),
    confirm: t('tags.create.confirm'),
    maxLength: 500,
  });
  if (!text || !pathSegments(text).length) return null;
  const tag = await createTagFromText(api, text, parent);
  toast(t('tags.create.done', { name: tag.path }), { type: 'success' });
  return tag;
}

export async function renameTag(api, tag) {
  const name = await promptDialog({ title: t('tags.rename.title'), label: t('tags.rename.label'), value: tag.name, confirm: t('common.save'), maxLength: 200, hint: t('tags.rename.hint') });
  if (name === null || name === tag.name) return null;
  if (name.includes('/')) throw Object.assign(new Error(t('tags.rename.noSlash')), { code: 'client' });
  const out = await api.patch(`/tags/${tag.id}`, { name });
  invalidateTags({ id: tag.id });
  return out;
}

/** Re-parents `tag` under `parentId` (null = root). */
export async function moveTag(api, tag, parentId) {
  const out = await api.patch(`/tags/${tag.id}`, { parent_id: parentId });
  invalidateTags({ id: tag.id });
  toast(t('tags.move.done', { name: out.path }), { type: 'success' });
  return out;
}

/**
 * A dialog listing tags matching a typed text (Unicode-aware), for choosing a
 * parent or a merge target. Resolves the TagInfo, `{ root: true }` (when allowRoot)
 * or null.
 */
export function chooseTag(api, { title, exclude = new Set(), allowRoot = false, confirm }) {
  let chosen = null;
  const d = openDialog({
    title,
    content: (close) => {
      const s = scope();
      const input = h('input', { type: 'search', placeholder: t('tags.choose.search'), 'aria-label': t('tags.choose.search'), autocomplete: 'off', dataset: { testid: 'tag-choose-search' } });
      const list = h('ul', { class: 'tag-choose-list list-plain', role: 'listbox', 'aria-label': title });
      let tree = null;
      const pick = (v) => {
        chosen = v;
        close('pick');
      };
      const render = () => {
        if (!tree) return;
        const q = input.value;
        const items = foldKey(q) ? matchTags(tree, q, 50, { exclude }) : tree.list.filter((x) => !exclude.has(x.id)).slice().sort((a, b) => a.path.localeCompare(b.path)).slice(0, 50);
        list.replaceChildren(
          allowRoot ? h('li', { role: 'presentation' }, h('button', { type: 'button', role: 'option', class: 'tag-choose-item', dataset: { root: '1' }, on: { click: () => pick({ root: true }) } }, h('strong', null, t('tags.choose.root')))) : null,
          ...items.map((tg) => h('li', { role: 'presentation' },
            h('button', { type: 'button', role: 'option', class: 'tag-choose-item', dataset: { tagId: tg.id }, on: { click: () => pick(tg) } },
              h('span', null, tg.path), h('span', { class: 'muted small' }, ` · ${t('tags.count.total', { count: tg.total_count })}`)))));
      };
      s.listen(input, 'input', render);
      s.listen(input, 'keydown', (e) => {
        if (e.key === 'Enter') {
          e.preventDefault();
          list.querySelector('button')?.click();
        }
      });
      loadTags(api).then((tr) => {
        tree = tr;
        render();
      });
      return s.component(h('div', { class: 'stack' }, input, list, confirm ? h('p', { class: 'muted small' }, confirm) : null));
    },
    actions: [{ label: t('common.cancel'), value: null }],
  });
  return d.result.then(() => chosen);
}

/** "Move to…" dialog: picks a new parent (or root) that is not inside `tag`. */
export async function moveTagDialog(api, tag) {
  const tree = await loadTags(api);
  const exclude = new Set([tag.id, ...tree.descendants(tag.id).map((x) => x.id)]);
  const target = await chooseTag(api, { title: t('tags.move.title', { name: tag.path }), exclude, allowRoot: !!tag.parent_id });
  if (!target) return null;
  return moveTag(api, tag, target.root ? null : target.id);
}

/** Merges `tags` into a chosen (or given) target. */
export async function mergeTags(api, tags, into = null) {
  let target = into;
  if (!target) {
    const tree = await loadTags(api);
    const exclude = new Set(tags.map((x) => x.id));
    target = await chooseTag(api, { title: t('tags.merge.title', { count: tags.length }), exclude, confirm: t('tags.merge.hint') });
    if (!target) return null;
    if (tags.some((x) => tree.isWithin(target.id, x.id))) {
      // Merging a tag into its own descendant would orphan the subtree.
      throw Object.assign(new Error(t('tags.merge.intoDescendant')), { code: 'client' });
    }
  }
  const ok = await confirmDialog({
    title: t('tags.merge.confirmTitle'),
    message: t('tags.merge.confirmMessage', { count: tags.length, names: tags.map((x) => x.path).join(', '), into: target.path }),
    confirm: t('tags.merge.confirm'),
  });
  if (!ok) return null;
  const out = await api.post('/tags/merge', { tags: tags.map((x) => x.id), into: target.id });
  invalidateTags({ merged: tags.map((x) => x.id), into: target.id });
  bus.emit('media:changed', { ids: [] });
  toast(t('tags.merge.done', { into: out.path }), { type: 'success' });
  return out;
}

/** Deletes a tag and its subtree after a confirmation showing what is affected. */
export async function deleteTag(api, tag) {
  const tree = await loadTags(api);
  const sub = tree.descendants(tag.id);
  const fresh = tree.byId.get(tag.id) ?? tag;
  const ok = await confirmDialog({
    title: t('tags.delete.title', { name: fresh.path }),
    message: sub.length
      ? t('tags.delete.messageSubtree', { count: sub.length, media: fresh.total_count, name: fresh.path })
      : t('tags.delete.message', { count: fresh.media_count, name: fresh.path }),
    confirm: sub.length ? t('tags.delete.confirmSubtree', { count: sub.length + 1 }) : t('common.delete'),
    danger: true,
  });
  if (!ok) return null;
  await api.del(`/tags/${tag.id}`);
  invalidateTags({ deleted: tag.id });
  bus.emit('media:changed', { ids: [] });
  toast(t('tags.delete.done', { name: fresh.path }), { type: 'success' });
  return true;
}
