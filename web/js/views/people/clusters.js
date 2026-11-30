// /people/unknown — review unnamed face clusters: big face-crop tiles, all faces of
// a cluster (GET /faces/clusters/{id}/faces, each opening its photo in the viewer),
// name a cluster (a new person, or the whole cluster to an existing person in one
// call), merge several clusters into one person, dismiss (with Undo).

import { api as unbound, createPager } from '../../core/api.js';
import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { hasRole } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { createViewerHost } from '../../media/viewer.js';
import { assignToPerson, faceImg, peopleTabs, pickPersonDialog } from './common.js';
import './strings.js';

const BIG = 6;
const FACES_PAGE = 60;

export default async function ClustersView(ctx) {
  const editor = hasRole('editor');
  const pager = createPager(ctx.api, '/faces/clusters', { query: { limit: 40 } });
  const list = h('ul', { class: 'cluster-list', dataset: { testid: 'clusters' } });
  const empty = h('p', { class: 'muted', hidden: true }, t('people.clusters.empty'));
  const more = h('button', { type: 'button', hidden: true, on: { click: () => load().catch(toastError) } }, t('common.loadMore'));
  const selected = new Map(); // cluster id → cluster
  const bar = h('div', { class: 'people-selbar', hidden: true });
  // The viewer opens over this page for the photos of expanded clusters.
  let viewerIds = [];
  const host = createViewerHost(ctx, { ids: () => viewerIds });

  function renderBar() {
    bar.hidden = selected.size === 0;
    bar.replaceChildren(
      h('span', null, t('people.selected', { count: selected.size })),
      h('button', { type: 'button', class: 'primary', dataset: { action: 'merge-clusters' }, on: { click: () => name(Array.from(selected.values())) } }, t('people.clusters.mergeSelected')),
      h('button', { type: 'button', on: { click: () => { selected.clear(); for (const cb of list.querySelectorAll('input[type=checkbox]')) cb.checked = false; renderBar(); } } }, t('people.clearSelection')));
  }

  /** The full face list of a cluster, paged, under its card. */
  function allFaces(c, holder, toggle) {
    const faces = createPager(ctx.api, `/faces/clusters/${c.id}/faces`, { query: { limit: FACES_PAGE } });
    const grid = h('ul', { class: 'face-grid cluster-all', dataset: { testid: 'cluster-faces' } });
    const moreFaces = h('button', { type: 'button', hidden: true }, t('people.facesMore'));
    const page = async () => {
      moreFaces.disabled = true;
      try {
        const items = await faces.more();
        grid.append(...items.map((f) => h('li', { class: 'face-tile', dataset: { faceId: f.id, mediaId: f.media_id } },
          h('button', {
            type: 'button', class: 'face-open', 'aria-label': t('people.facePhoto'), title: t('people.facePhoto'),
            on: { click: () => { viewerIds = [...grid.querySelectorAll('[data-media-id]')].map((x) => Number(x.dataset.mediaId)); host.open(f.media_id); } },
          }, faceImg(f.id, { size: 'lg', alt: t('people.viewer.faceUnknown') })))));
        moreFaces.hidden = faces.done;
      } catch (e) {
        if (e?.code === 'not_found') {
          // The cluster is gone (named or dismissed elsewhere).
          holder.replaceChildren(h('p', { class: 'muted' }, t('people.clusters.gone')));
          toggle.hidden = true;
        } else {
          toastError(e);
        }
      } finally {
        moreFaces.disabled = false;
      }
    };
    moreFaces.addEventListener('click', page);
    holder.replaceChildren(grid, moreFaces);
    return page();
  }

  function card(c) {
    const cb = editor ? h('input', {
      type: 'checkbox', class: 'cluster-check', 'aria-label': t('people.clusters.select', { count: c.size }),
      on: { change: () => { if (cb.checked) selected.set(c.id, c); else selected.delete(c.id); renderBar(); } },
    }) : null;
    const faces = c.sample.slice(0, BIG).map((f) => h('li', null, faceImg(f.id, { size: 'xl', alt: t('people.viewer.faceUnknown') })));
    const sample = h('ul', { class: 'cluster-faces' }, faces);
    const holder = h('div', { class: 'cluster-all-holder', hidden: true });
    const toggle = h('button', { type: 'button', class: 'small', dataset: { action: 'cluster-all' }, 'aria-expanded': 'false' }, t('people.clusters.showAll', { count: c.size }));
    let loaded = false;
    toggle.addEventListener('click', () => {
      const open = holder.hidden;
      holder.hidden = !open;
      sample.hidden = open;
      toggle.setAttribute('aria-expanded', String(open));
      toggle.textContent = open ? t('people.clusters.showSample') : t('people.clusters.showAll', { count: c.size });
      if (open && !loaded) {
        loaded = true;
        allFaces(c, holder, toggle);
      }
    });
    return h('li', { class: 'cluster-card card', dataset: { clusterId: c.id } },
      h('div', { class: 'row-between' },
        h('div', { class: 'row' }, cb, h('strong', null, t('people.clusters.size', { count: c.size })), toggle),
        editor ? h('div', { class: 'row' },
          h('button', { type: 'button', class: 'primary', dataset: { action: 'name-cluster' }, on: { click: () => name([c]) } }, t('people.clusters.name')),
          h('button', { type: 'button', dataset: { action: 'dismiss-cluster' }, on: { click: () => dismiss(c) } }, t('people.clusters.dismiss'))) : null),
      sample, holder);
  }

  function removeCard(c) {
    list.querySelector(`li[data-cluster-id="${c.id}"]`)?.remove();
    selected.delete(c.id);
    renderBar();
    if (!list.children.length) empty.hidden = !pager.done;
  }

  async function name(clusters) {
    if (!clusters.length) return;
    const target = await pickPersonDialog({ api: ctx.api, title: t('people.clusters.nameTitle') });
    if (!target) return;
    try {
      // The first cluster makes (or goes to) the person, the others join it.
      let person = await assignToPerson(ctx.api, { clusterId: clusters[0].id }, target);
      for (const c of clusters.slice(1)) person = await assignToPerson(ctx.api, { clusterId: c.id }, { id: person.id, name: person.name });
      for (const c of clusters) removeCard(c);
      toast(t('people.clusters.named', { name: person.name }), { type: 'success' });
      bus.emit('media:changed', { ids: [] });
    } catch (e) {
      toastError(e);
    }
  }

  async function dismiss(c) {
    const li = list.querySelector(`li[data-cluster-id="${c.id}"]`);
    const next = li?.nextElementSibling ?? null;
    try {
      await ctx.api.post(`/faces/clusters/${c.id}/dismiss`, {});
    } catch (e) {
      toastError(e);
      return;
    }
    removeCard(c);
    toast(t('people.clusters.dismissed'), {
      action: {
        label: t('common.undo'),
        run: async () => {
          try {
            // Not bound to the view: the undo may come after leaving the page.
            await unbound.post(`/faces/clusters/${c.id}/restore`, {});
            if (ctx.signal.aborted) return;
            const back = card(c);
            if (next?.isConnected) next.before(back);
            else list.prepend(back);
            empty.hidden = true;
            toast(t('people.clusters.restored'));
          } catch (e) {
            toastError(e);
          }
        },
      },
    });
  }

  async function load() {
    const items = await pager.more();
    list.append(...items.map(card));
    more.hidden = pager.done;
    empty.hidden = list.children.length > 0;
  }
  await load();

  return {
    el: h('section', { class: 'view view-wide view-people-clusters' },
      h('div', { class: 'view-header' }, h('h1', null, t('people.title'))),
      peopleTabs(ctx.path),
      bar, list, empty, more),
    update: (c) => host.update(c),
    destroy: () => host.destroy(),
  };
}
