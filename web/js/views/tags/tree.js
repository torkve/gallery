// Tags: the collapsible tag tree (ARIA tree) with own / inherited counts, a filter,
// create (nested paths), rename, move (drag a row onto another, or onto the root
// strip; or "Move to…"), merge (checkbox selection), delete subtree.
//
// Keyboard (tree pattern): ↑/↓ move, → expands / enters, ← collapses / goes to the
// parent, Home/End, Enter opens the tag, F2 renames, Delete deletes, Shift+F10 or
// the context-menu key opens the row's actions (editors).

import { h, focus } from '../../core/dom.js';
import { formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { hasRole } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { menuButton } from '../../core/ui/menu.js';
import { toastError } from '../../core/ui/toast.js';
import { mediaDropTarget } from '../organize/dnd.js';
import { createTag, deleteTag, mergeTags, moveTag, moveTagDialog, renameTag } from './actions.js';
import { foldKey, invalidateTags, loadTags } from './model.js';
import './strings.js';

const EXPANDED_KEY = 'gallery.tags.expanded';
const TAG_MIME = 'application/x-gallery-tag';

function loadExpanded() {
  try {
    return new Set(JSON.parse(localStorage.getItem(EXPANDED_KEY) ?? '[]'));
  } catch {
    return new Set();
  }
}

function saveExpanded(set) {
  try {
    localStorage.setItem(EXPANDED_KEY, JSON.stringify([...set].slice(0, 2000)));
  } catch {
    // ignore
  }
}

export default async function TagsView(ctx) {
  const editor = hasRole('editor');
  let tree = await loadTags(ctx.api, { fresh: true });
  const expanded = loadExpanded();
  const checked = new Map(); // id → tag (merge selection)
  let filter = ctx.query.get('q') ?? '';
  let focusId = null;
  let dragId = null;

  const treeEl = h('ul', { class: 'tag-tree', role: 'tree', 'aria-label': t('nav.tags'), 'aria-multiselectable': editor ? 'true' : undefined });
  const countEl = h('span', { class: 'muted', role: 'status' });
  const filterInput = h('input', { type: 'search', value: filter, placeholder: t('tags.filter'), 'aria-label': t('tags.filter'), class: 'tags-filter', dataset: { testid: 'tags-filter' } });
  const newBtn = editor ? h('button', { type: 'button', class: 'primary', dataset: { action: 'new-tag' } }, icon('plus'), h('span', null, t('tags.create.button'))) : null;
  const mergeBtn = h('button', { type: 'button', hidden: true, dataset: { action: 'merge-tags' } });
  const rootDrop = editor ? h('div', { class: 'tag-root-drop', hidden: true }, t('tags.move.dropRoot')) : null;
  const empty = h('p', { class: 'muted', hidden: true });

  const run = (fn) => async (...a) => {
    try {
      // Mutations invalidate the cached tree; tags:changed re-renders.
      return await fn(...a);
    } catch (e) {
      toastError(e);
      return null;
    }
  };

  async function reload() {
    tree = await loadTags(ctx.api, { fresh: true });
    render();
  }

  function visibleTags() {
    // With a filter: matching tags plus their ancestors (expanded), else the
    // expanded part of the tree.
    const out = [];
    const q = foldKey(filter);
    let keep = null;
    if (q) {
      keep = new Set();
      for (const k of tree.keyed) {
        if (k.name.includes(q) || k.path.includes(q)) {
          keep.add(k.tag.id);
          for (const a of tree.ancestors(k.tag.id)) keep.add(a.id);
        }
      }
    }
    const walk = (parentId, level) => {
      for (const tag of tree.children(parentId)) {
        if (keep && !keep.has(tag.id)) continue;
        const kids = tree.children(tag.id);
        const hasKids = keep ? kids.some((k) => keep.has(k.id)) : kids.length > 0;
        const open = hasKids && (keep ? true : expanded.has(tag.id));
        out.push({ tag, level, hasKids, open });
        if (open) walk(tag.id, level + 1);
      }
    };
    walk(null, 1);
    return out;
  }

  function row({ tag, level, hasKids, open }, index, size) {
    const toggle = hasKids
      ? h('button', { type: 'button', class: 'icon-button tag-toggle', tabindex: '-1', 'aria-hidden': 'true', on: { click: (e) => { e.stopPropagation(); setOpen(tag.id, !open); } } }, icon(open ? 'chevronDown' : 'chevronRight'))
      : h('span', { class: 'tag-toggle-space' });
    const check = editor ? h('input', {
      type: 'checkbox', class: 'tag-check', tabindex: '-1', checked: checked.has(tag.id),
      'aria-label': t('tags.selectTag', { name: tag.path }),
      on: {
        click: (e) => e.stopPropagation(),
        change: (e) => {
          if (e.target.checked) checked.set(tag.id, tag);
          else checked.delete(tag.id);
          updateMerge();
          li.setAttribute('aria-selected', String(e.target.checked));
        },
      },
    }) : null;
    const counts = h('span', { class: 'tag-counts muted small', title: t('tags.count.title', { own: tag.media_count, total: tag.total_count }) },
      formatNumber(tag.media_count), tag.total_count !== tag.media_count ? h('span', { class: 'tag-count-total' }, ` / ${formatNumber(tag.total_count)}`) : null);
    const menu = editor ? menuButton({
      label: t('tags.actions', { name: tag.name }),
      icon: 'more',
      class: 'tag-menu',
      items: () => [
        { label: t('tags.create.child'), icon: 'plus', run: () => run(() => createTag(ctx.api, tag).then((x) => { if (x) expanded.add(tag.id); return x; }))() },
        { label: t('common.rename'), icon: 'edit', run: run(() => renameTag(ctx.api, tag)) },
        { label: t('tags.move.button'), run: run(() => moveTagDialog(ctx.api, tag)) },
        { label: t('tags.merge.into'), run: run(() => mergeTags(ctx.api, [tag])) },
        { separator: true },
        { label: t('tags.delete.button'), icon: 'trash', danger: true, run: run(() => deleteTag(ctx.api, tag)) },
      ],
    }) : null;
    if (menu) menu.tabIndex = -1;
    const label = h('a', { href: `/tags/${tag.id}`, class: 'tag-name', tabindex: '-1' }, tag.name);
    const li = h('li', {
      role: 'treeitem',
      class: 'tag-row',
      tabindex: tag.id === focusId ? '0' : '-1',
      'aria-level': String(level),
      'aria-setsize': String(size),
      'aria-posinset': String(index + 1),
      'aria-expanded': hasKids ? String(open) : undefined,
      'aria-selected': editor ? String(checked.has(tag.id)) : undefined,
      draggable: editor ? 'true' : undefined,
      dataset: { tagId: tag.id, level },
      style: { '--level': String(level - 1) },
    }, h('div', { class: 'tag-row-inner' }, toggle, check, label, counts, menu));
    li.addEventListener('focus', () => {
      focusId = tag.id;
    });
    li.addEventListener('click', (e) => {
      if (e.target.closest('button, input, a')) return;
      focusItem(li);
    });
    if (editor) {
      li.addEventListener('dragstart', (e) => {
        dragId = tag.id;
        e.dataTransfer.setData(TAG_MIME, String(tag.id));
        e.dataTransfer.setData('text/plain', tag.path);
        e.dataTransfer.effectAllowed = 'move';
        li.classList.add('dragging');
        if (rootDrop && tag.parent_id) rootDrop.hidden = false;
      });
      li.addEventListener('dragend', () => {
        dragId = null;
        li.classList.remove('dragging');
        if (rootDrop) rootDrop.hidden = true;
        for (const x of treeEl.querySelectorAll('.drop-target-active')) x.classList.remove('drop-target-active');
      });
      li.addEventListener('dragover', (e) => {
        if (!Array.from(e.dataTransfer.types).includes(TAG_MIME) || dragId === null) return;
        if (tree.isWithin(tag.id, dragId)) return; // not into itself or its subtree
        e.preventDefault();
        e.stopPropagation();
        e.dataTransfer.dropEffect = 'move';
        li.classList.add('drop-target-active');
      });
      li.addEventListener('dragleave', (e) => {
        if (!li.contains(e.relatedTarget)) li.classList.remove('drop-target-active');
      });
      li.addEventListener('drop', (e) => {
        if (!Array.from(e.dataTransfer.types).includes(TAG_MIME)) return;
        e.preventDefault();
        e.stopPropagation();
        li.classList.remove('drop-target-active');
        const id = Number(e.dataTransfer.getData(TAG_MIME));
        const moving = tree.byId.get(id);
        if (!moving || tree.isWithin(tag.id, id) || moving.parent_id === tag.id) return;
        expanded.add(tag.id);
        saveExpanded(expanded);
        run(() => moveTag(ctx.api, moving, tag.id))();
      });
      // Media dropped on a tag row: attach the tag.
      li._offMedia = mediaDropTarget(li, (ids) => run(async () => {
        await ctx.api.post(`/tags/${tag.id}/attach`, { media: ids });
        invalidateTags({ counts: true });
        bus.emit('media:changed', { ids });
        return true;
      })());
    }
    return li;
  }

  function render() {
    for (const li of treeEl.querySelectorAll('.tag-row')) li._offMedia?.();
    const rows = visibleTags();
    // Sibling positions for aria-posinset/setsize.
    const sizes = new Map();
    const pos = rows.map((r) => {
      const key = `${r.tag.parent_id ?? 0}`;
      const n = sizes.get(key) ?? 0;
      sizes.set(key, n + 1);
      return n;
    });
    if (focusId === null || !rows.some((r) => r.tag.id === focusId)) focusId = rows[0]?.tag.id ?? null;
    // Keep keyboard focus on the same tag across re-renders (rename, move, merge…):
    // a dialog that closed returned focus to the old, now detached row.
    const hadFocus = treeEl.contains(document.activeElement) || document.activeElement === document.body;
    treeEl.replaceChildren(...rows.map((r, i) => row(r, pos[i], sizes.get(`${r.tag.parent_id ?? 0}`))));
    if (hadFocus && focusId !== null && !document.querySelector('dialog[open]')) {
      const li = treeEl.querySelector(`[data-tag-id="${focusId}"]`);
      if (li && (document.activeElement === document.body || !document.activeElement?.isConnected)) focusItem(li);
    }
    const own = tree.list.length;
    countEl.textContent = t('tags.count.tags', { count: own });
    empty.hidden = rows.length > 0;
    empty.textContent = filter ? t('tags.filterEmpty') : t('tags.empty');
    for (const [id] of checked) if (!tree.byId.has(id)) checked.delete(id);
    updateMerge();
  }

  function updateMerge() {
    mergeBtn.hidden = !editor || checked.size < 1;
    mergeBtn.textContent = t('tags.merge.selected', { count: checked.size });
  }

  function setOpen(id, open) {
    if (open) expanded.add(id);
    else expanded.delete(id);
    saveExpanded(expanded);
    focusId = id;
    render();
    focusItem(treeEl.querySelector(`[data-tag-id="${id}"]`));
  }

  function items() {
    return Array.from(treeEl.querySelectorAll('.tag-row'));
  }

  function focusItem(li) {
    if (!li) return;
    for (const x of items()) x.tabIndex = -1;
    li.tabIndex = 0;
    focusId = Number(li.dataset.tagId);
    focus(li);
  }

  ctx.scope.listen(treeEl, 'keydown', (e) => {
    const li = e.target.closest?.('.tag-row');
    if (!li || e.target !== li) return;
    const all = items();
    const i = all.indexOf(li);
    const id = Number(li.dataset.tagId);
    const tag = tree.byId.get(id);
    const open = li.getAttribute('aria-expanded');
    switch (e.key) {
      case 'ArrowDown':
        e.preventDefault();
        focusItem(all[i + 1]);
        break;
      case 'ArrowUp':
        e.preventDefault();
        focusItem(all[i - 1]);
        break;
      case 'Home':
        e.preventDefault();
        focusItem(all[0]);
        break;
      case 'End':
        e.preventDefault();
        focusItem(all[all.length - 1]);
        break;
      case 'ArrowRight':
        e.preventDefault();
        if (open === 'false') setOpen(id, true);
        else if (open === 'true') focusItem(all[i + 1]);
        break;
      case 'ArrowLeft':
        e.preventDefault();
        if (open === 'true') setOpen(id, false);
        else if (tag?.parent_id) focusItem(treeEl.querySelector(`[data-tag-id="${tag.parent_id}"]`));
        break;
      case 'Enter':
        e.preventDefault();
        ctx.navigate(`/tags/${id}`);
        break;
      case ' ':
        if (editor) {
          e.preventDefault();
          li.querySelector('.tag-check')?.click();
        }
        break;
      case 'ContextMenu':
      case 'F10':
        // Shift+F10 / the context-menu key open the row's actions.
        if (editor && (e.key === 'ContextMenu' || e.shiftKey)) {
          e.preventDefault();
          li.querySelector('.tag-menu')?.click();
        }
        break;
      case 'F2':
        if (editor && tag) {
          e.preventDefault();
          run(() => renameTag(ctx.api, tag))();
        }
        break;
      case 'Delete':
        if (editor && tag) {
          e.preventDefault();
          run(() => deleteTag(ctx.api, tag))();
        }
        break;
      default:
        break;
    }
  });

  if (rootDrop) {
    rootDrop.addEventListener('dragover', (e) => {
      if (!Array.from(e.dataTransfer.types).includes(TAG_MIME)) return;
      e.preventDefault();
      rootDrop.classList.add('drop-target-active');
    });
    rootDrop.addEventListener('dragleave', () => rootDrop.classList.remove('drop-target-active'));
    rootDrop.addEventListener('drop', (e) => {
      e.preventDefault();
      rootDrop.classList.remove('drop-target-active');
      const moving = tree.byId.get(Number(e.dataTransfer.getData(TAG_MIME)));
      if (moving?.parent_id) run(() => moveTag(ctx.api, moving, null))();
    });
  }

  newBtn?.addEventListener('click', run(() => createTag(ctx.api)));
  mergeBtn.addEventListener('click', run(async () => {
    const r = await mergeTags(ctx.api, [...checked.values()]);
    if (r) checked.clear();
    return r;
  }));
  let timer = null;
  ctx.scope.listen(filterInput, 'input', () => {
    clearTimeout(timer);
    timer = setTimeout(() => {
      filter = filterInput.value;
      render();
    }, 120);
  });
  ctx.scope.add(() => clearTimeout(timer));
  ctx.scope.add(bus.on('tags:changed', () => {
    reload().catch(toastError);
  }));
  render();

  const el = h('section', { class: 'view view-tags' },
    h('div', { class: 'view-header' }, h('h1', null, t('nav.tags')), countEl),
    h('div', { class: 'row tags-toolbar' }, filterInput, newBtn, mergeBtn),
    h('p', { class: 'muted small' }, t('tags.legend')),
    rootDrop,
    h('div', { class: 'card tag-tree-card' }, treeEl, empty));
  return { el };
}
