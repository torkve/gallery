// One tag: breadcrumb path, own / inherited counts, child tags, actions, and the
// shared grid of media with this tag or any descendant (GET /media?tag=).

import { h } from '../../core/dom.js';
import { formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { hasRole } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { menuButton } from '../../core/ui/menu.js';
import { toastError } from '../../core/ui/toast.js';
import { createMediaGrid } from '../../media/grid.js';
import '../organize/bulk.js';
import { createTag, deleteTag, mergeTags, moveTagDialog, renameTag } from './actions.js';
import { loadTags } from './model.js';
import './strings.js';

export default async function TagView(ctx) {
  const id = Number(ctx.params.id);
  let tree = await loadTags(ctx.api, { fresh: true });
  let tag = tree.byId.get(id);
  if (!tag) {
    const { ApiError } = await import('../../core/api.js');
    throw new ApiError({ status: 404, code: 'not_found', message: 'tag' });
  }
  const editor = hasRole('editor');
  const title = h('h1', null, tag.name);
  const crumbs = h('nav', { class: 'tag-crumbs small', 'aria-label': t('tags.breadcrumb') });
  const counts = h('p', { class: 'muted' });
  const children = h('ul', { class: 'tag-chips list-plain', 'aria-label': t('tags.children') });

  function renderHeader() {
    title.textContent = tag.name;
    crumbs.replaceChildren(h('a', { href: '/tags' }, t('nav.tags')),
      ...tree.ancestors(id).flatMap((a) => [' / ', h('a', { href: `/tags/${a.id}` }, a.name)]),
      ' / ', h('span', { 'aria-current': 'page' }, tag.name));
    counts.textContent = tag.total_count !== tag.media_count
      ? t('tags.detail.counts', { own: formatNumber(tag.media_count), total: formatNumber(tag.total_count) })
      : t('tags.count.items', { count: tag.media_count });
    const kids = tree.children(id);
    children.replaceChildren(...kids.map((k) => h('li', { class: 'tag-chip' }, h('a', { href: `/tags/${k.id}` }, k.name, h('span', { class: 'muted small' }, ` ${formatNumber(k.total_count)}`)))));
    children.hidden = !kids.length;
    ctx.setTitle(tag.path);
  }

  const act = (fn) => async () => {
    try {
      await fn();
    } catch (e) {
      toastError(e);
    }
  };

  const menu = editor ? menuButton({
    label: t('tags.actions', { name: tag.name }),
    icon: 'more',
    items: () => [
      { label: t('tags.create.child'), icon: 'plus', run: act(() => createTag(ctx.api, tag)) },
      { label: t('common.rename'), icon: 'edit', run: act(() => renameTag(ctx.api, tag)) },
      { label: t('tags.move.button'), run: act(() => moveTagDialog(ctx.api, tag)) },
      { label: t('tags.merge.into'), run: act(async () => {
        const out = await mergeTags(ctx.api, [tag]);
        if (out) ctx.navigate(`/tags/${out.id}`, { replace: true });
      }) },
      { separator: true },
      { label: t('tags.delete.button'), icon: 'trash', danger: true, run: act(async () => {
        if (await deleteTag(ctx.api, tag)) ctx.navigate('/tags');
      }) },
    ],
  }) : null;
  if (menu) menu.dataset.testid = 'tag-menu';

  const grid = createMediaGrid(ctx, { query: { tag: id }, group: 'day', empty: t('tags.detail.empty') });

  ctx.scope.add(bus.on('tags:changed', async (d) => {
    if (d?.deleted === id || d?.merged?.includes(id)) return;
    try {
      tree = await loadTags(ctx.api, { fresh: true });
      const fresh = tree.byId.get(id);
      if (!fresh) return;
      tag = fresh;
      renderHeader();
    } catch (e) {
      toastError(e);
    }
  }));

  renderHeader();
  await grid.ready;
  const el = h('section', { class: 'view view-tag' },
    h('div', { class: 'view-header' }, h('div', { class: 'stack-tight' }, crumbs, title), h('div', { class: 'row' }, editor ? h('a', { class: 'button', href: '/tags' }, icon('tags'), h('span', null, t('tags.allTags'))) : null, menu)),
    counts, children, grid.el);
  return { el, title: tag.path, destroy: () => grid.destroy(), update: (c) => grid.update(c) };
}
