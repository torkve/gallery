// Duplicates: groups of media with identical content (GET /duplicates), shown side
// by side with the facts that tell them apart (file, folder, date, rating, event,
// tags, edits); "Keep this one" trashes the others of the group, "Trash" a single
// copy. Details are read per group when it scrolls into view.

import { createPager } from '../../core/api.js';
import { h } from '../../core/dom.js';
import { formatBytes, formatDateTime, formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { hasRole } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { confirmDialog } from '../../core/ui/dialog.js';
import { withBusy } from '../../core/ui/form.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { createThumbLoader } from '../../media/thumbs.js';
import { createViewerHost } from '../../media/viewer.js';
import { eventLabel } from '../organize/pickers.js';
import './strings.js';

const FIELDS = [
  ['file', (d) => d.file_name],
  ['folder', (d) => {
    const master = (d.files ?? []).find((f) => f.role === 'master') ?? d.files?.[0];
    const p = master?.rel_path ?? '';
    return p.includes('/') ? p.slice(0, p.lastIndexOf('/')) : p;
  }],
  ['size', (d) => formatBytes(d.size)],
  ['taken', (d) => (d.taken_at ? d.taken_at.local.replace('T', ' ') : '—')],
  ['imported', (d) => formatDateTime(d.imported_at)],
  ['dimensions', (d) => (d.width && d.height ? `${d.width} × ${d.height}` : '—')],
  ['rating', (d) => (d.rating < 0 ? t('duplicates.rejected') : '★'.repeat(d.rating) || '—')],
  ['flagged', (d) => (d.flagged ? t('duplicates.yes') : '—')],
  ['title', (d) => d.title || '—'],
  ['event', (d) => (d.event ? eventLabel(d.event) : '—')],
  ['tags', (d) => (d.tags ?? []).map((x) => x.path).sort().join(', ') || '—'],
  ['edits', (d) => (d.edits || (d.files ?? []).some((f) => f.role === 'edited') ? t('duplicates.edited') : '—')],
];

export default async function DuplicatesView(ctx) {
  const editor = hasRole('editor');
  const pager = createPager(ctx.api, '/duplicates', { query: { limit: 50 } });
  const loader = ctx.scope.own(createThumbLoader({ rootMargin: '400px' }));
  const listEl = h('div', { class: 'dup-groups' });
  const more = h('button', { type: 'button', hidden: true }, t('common.loadMore'));
  const countEl = h('span', { class: 'muted', role: 'status' });
  const empty = h('p', { class: 'muted', hidden: true }, t('duplicates.empty'));
  let groups = 0;
  let viewIds = [];
  const viewer = createViewerHost(ctx, { ids: () => viewIds });

  const io = new IntersectionObserver((entries) => {
    for (const e of entries) {
      if (e.isIntersecting) {
        io.unobserve(e.target);
        e.target._load?.();
      }
    }
  }, { rootMargin: '300px' });
  ctx.scope.add(() => io.disconnect());

  async function trash(ids, groupEl) {
    await ctx.api.post('/media/trash', { media: ids });
    bus.emit('media:changed', { ids });
    for (const id of ids) groupEl.querySelector(`[data-media-id="${id}"]`)?.classList.add('dup-trashed');
    const left = groupEl.querySelectorAll('.dup-item:not(.dup-trashed)').length;
    if (left <= 1) {
      groupEl.classList.add('dup-resolved');
      groupEl.querySelector('.dup-resolved-note').hidden = false;
    }
    toast(t('duplicates.trashed', { count: ids.length }), {
      type: 'success',
      action: { label: t('common.undo'), run: () => ctx.api.post('/media/restore', { media: ids }).then(() => {
        for (const id of ids) groupEl.querySelector(`[data-media-id="${id}"]`)?.classList.remove('dup-trashed');
        groupEl.classList.remove('dup-resolved');
        groupEl.querySelector('.dup-resolved-note').hidden = true;
        bus.emit('media:changed', { ids });
      }).catch(toastError) },
    });
  }

  function groupCard(g) {
    const items = g.media;
    const table = h('table', { class: 'dup-compare' });
    const cols = items.map((m) => {
      const img = h('img', { class: 'dup-thumb', alt: m.title || t('duplicates.copy', { n: items.indexOf(m) + 1 }), loading: 'lazy' });
      loader.observe(img, m, 256);
      const keep = editor ? h('button', { type: 'button', class: 'primary small', dataset: { action: 'keep' } }, icon('check'), h('span', null, t('duplicates.keep'))) : null;
      const del = editor ? h('button', { type: 'button', class: 'small', dataset: { action: 'trash-one' } }, icon('trash'), h('span', null, t('duplicates.trash'))) : null;
      keep?.addEventListener('click', () => withBusy(keep, async () => {
        const others = items.filter((x) => x.id !== m.id).map((x) => x.id);
        const ok = await confirmDialog({ title: t('duplicates.keepTitle'), message: t('duplicates.keepMessage', { count: others.length }), confirm: t('duplicates.keepConfirm') });
        if (ok) await trash(others, card).catch(toastError);
      }));
      del?.addEventListener('click', () => withBusy(del, () => trash([m.id], card).catch(toastError)));
      return h('th', { scope: 'col', class: 'dup-item', dataset: { mediaId: m.id } },
        h('a', { href: `/duplicates?view=${m.id}`, on: { click: (e) => { e.preventDefault(); viewIds = items.map((x) => x.id); viewer.open(m.id); } } }, img),
        h('div', { class: 'row dup-actions' }, keep, del));
    });
    const tbody = h('tbody', null, h('tr', null, h('td', { colspan: String(items.length + 1), class: 'muted small' }, t('common.loading'))));
    table.append(h('thead', null, h('tr', null, h('td'), cols)), tbody);
    const card = h('article', { class: 'card dup-group', dataset: { hash: g.hash } },
      h('div', { class: 'row-between' }, h('h2', { class: 'dup-title' }, t('duplicates.group', { count: items.length })), h('code', { class: 'muted small mono dup-hash', title: g.hash }, g.hash.slice(0, 12))),
      h('div', { class: 'dup-scroll' }, table),
      h('p', { class: 'notice notice-success small dup-resolved-note', hidden: true }, t('duplicates.resolved')));
    card._load = async () => {
      try {
        const details = await Promise.all(items.map((m) => ctx.api.get(`/media/${m.id}`)));
        tbody.replaceChildren(...FIELDS.map(([key, get]) => {
          const values = details.map((d) => {
            try {
              return String(get(d) ?? '—');
            } catch {
              return '—';
            }
          });
          const differs = new Set(values).size > 1;
          return h('tr', { class: differs ? 'dup-differs' : '' },
            h('th', { scope: 'row' }, t(`duplicates.field.${key}`)),
            values.map((v) => h('td', null, v)));
        }));
      } catch (e) {
        tbody.replaceChildren(h('tr', null, h('td', { colspan: String(items.length + 1) }, t('duplicates.detailsFailed'))));
        toastError(e);
      }
    };
    io.observe(card);
    return card;
  }

  async function load() {
    const page = await pager.more();
    listEl.append(...page.map(groupCard));
    groups += page.length;
    more.hidden = pager.done;
    empty.hidden = groups > 0;
    countEl.textContent = pager.done ? t('duplicates.count', { count: groups, n: formatNumber(groups) }) : t('duplicates.countMore', { count: groups, n: formatNumber(groups) });
  }
  more.addEventListener('click', () => withBusy(more, () => load().catch(toastError)));
  await load();

  const el = h('section', { class: 'view view-duplicates' },
    h('div', { class: 'view-header' }, h('h1', null, t('nav.duplicates')), countEl),
    h('p', { class: 'muted small' }, t('duplicates.intro')),
    listEl, more, empty);
  return { el, update: (c) => viewer.update(c) };
}
