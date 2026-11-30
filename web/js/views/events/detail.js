// One event: the shared media grid filtered by the event, inline rename, comment,
// merge with other events, split, cover and delete. /events/none is the "No event"
// bucket (see noevent.js).

import { h, focus } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { hasRole } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { menuButton } from '../../core/ui/menu.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { createMediaGrid } from '../../media/grid.js';
import '../organize/bulk.js';
import { eventDateRange, eventLabel, pickEvent } from '../organize/pickers.js';
import { deleteEvent, editComment, mergeEvents, renameEvent } from './actions.js';
import './strings.js';

export default async function EventView(ctx) {
  if (ctx.params.id === 'none') {
    const mod = await import('./noevent.js');
    return mod.default(ctx);
  }
  const id = Number(ctx.params.id);
  let ev = await ctx.api.get(`/events/${id}`);
  const editor = hasRole('editor');

  const nameEl = h('h1', { class: 'event-title' }, eventLabel(ev));
  const nameWrap = h('div', { class: 'event-title-wrap' }, nameEl);
  const meta = h('p', { class: 'muted event-meta' });
  const comment = h('p', { class: 'event-comment' });
  const commentBtn = editor ? h('button', { type: 'button', class: 'link-button small', dataset: { action: 'edit-comment' } }) : null;

  function renderHeader() {
    nameEl.textContent = eventLabel(ev);
    meta.replaceChildren(
      [eventDateRange(ev), t('events.count.items', { count: ev.media_count })].filter(Boolean).join(' · '),
      ev.auto ? h('span', { class: 'badge' }, t('events.auto')) : null);
    comment.textContent = ev.comment ?? '';
    comment.hidden = !ev.comment;
    if (commentBtn) commentBtn.textContent = ev.comment ? t('events.comment.edit') : t('events.comment.add');
    ctx.setTitle(eventLabel(ev));
  }

  // Inline rename: the heading turns into an input (Enter saves, Escape cancels).
  function startRename() {
    const input = h('input', { type: 'text', class: 'event-title-input', value: ev.name ?? '', maxlength: 200, 'aria-label': t('events.rename.label'), placeholder: eventDateRange(ev) });
    let done = false;
    const finish = async (save) => {
      if (done) return;
      done = true;
      const value = input.value.trim();
      nameWrap.replaceChildren(nameEl, renameBtn ?? '');
      if (save && value !== (ev.name ?? '')) {
        try {
          ev = await ctx.api.patch(`/events/${id}`, { name: value || null });
          bus.emit('events:changed', { id });
          renderHeader();
        } catch (e) {
          toastError(e);
        }
      }
      focus(renameBtn ?? nameEl);
    };
    input.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        finish(true);
      } else if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        finish(false);
      }
    });
    input.addEventListener('blur', () => finish(true));
    nameWrap.replaceChildren(input);
    focus(input);
    input.select();
  }

  const renameBtn = editor ? h('button', { type: 'button', class: 'icon-button', 'aria-label': t('common.rename'), title: t('common.rename'), dataset: { action: 'rename-event' }, on: { click: startRename } }, icon('edit')) : null;
  if (renameBtn) nameWrap.append(renameBtn);
  if (editor) nameEl.addEventListener('dblclick', startRename);

  const run = (fn) => async () => {
    try {
      await fn();
    } catch (e) {
      toastError(e);
    }
  };

  commentBtn?.addEventListener('click', run(async () => {
    const out = await editComment(ctx.api, ev);
    if (out) {
      ev = out;
      renderHeader();
    }
  }));

  const menu = editor ? menuButton({
    label: t('common.more'),
    icon: 'more',
    items: () => [
      { label: t('common.rename'), icon: 'edit', run: startRename },
      { label: ev.comment ? t('events.comment.edit') : t('events.comment.add'), run: () => commentBtn.click() },
      { label: t('events.merge.with'), icon: 'events', run: run(mergeWith) },
      { label: t('events.split.howto'), run: () => toast(t('events.split.explain')) },
      { separator: true },
      { label: t('events.delete.button'), icon: 'trash', danger: true, run: run(remove) },
    ],
  }) : null;
  if (menu) menu.dataset.testid = 'event-menu';

  async function mergeWith() {
    const choice = await pickEvent({ api: ctx.api, title: t('events.merge.withTitle'), exclude: [id] });
    if (!choice || choice.create) return;
    const other = choice.event ?? await ctx.api.get(`/events/${choice.id}`);
    const out = await mergeEvents(ctx.api, [ev, other]);
    if (!out) return;
    if (out.id !== id) {
      ctx.navigate(`/events/${out.id}`, { replace: true });
      return;
    }
    ev = out;
    renderHeader();
    grid.refresh();
  }

  async function remove() {
    if (await deleteEvent(ctx.api, ev)) ctx.navigate('/events');
  }

  const grid = createMediaGrid(ctx, {
    query: { event: id },
    group: 'day',
    empty: t('events.detail.empty'),
  });

  // Media moved in or out of this event elsewhere (bulk bar, viewer): refresh counts.
  ctx.scope.add(bus.on('events:changed', (d) => {
    if (d?.deleted === id) return;
    ctx.api.get(`/events/${id}`).then((fresh) => {
      ev = fresh;
      renderHeader();
    }).catch((e) => {
      if (e?.code === 'not_found') ctx.navigate('/events', { replace: true });
    });
  }));

  renderHeader();
  await grid.ready;

  const el = h('section', { class: 'view view-event' },
    h('div', { class: 'view-header' }, nameWrap, h('div', { class: 'row' }, menu)),
    meta,
    h('div', { class: 'event-comment-wrap' }, comment, commentBtn),
    grid.el);

  return { el, title: eventLabel(ev), destroy: () => grid.destroy(), update: (c) => grid.update(c) };
}
