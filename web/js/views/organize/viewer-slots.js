// Viewer info-panel slots owned by 8c (registered in bulk.js):
// - 'tags': tag chips linking to the tag, × detaches (editors), a typeahead adds
//   an existing tag or creates one on Enter;
// - 'event': the event link, and "Change…" / "Remove" for editors.

import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { hasRole } from '../../core/session.js';
import { bus } from '../../core/store.js';
import { toastError } from '../../core/ui/toast.js';
import { moveToEvent, removeFromEvent } from '../events/actions.js';
import { invalidateTags } from '../tags/model.js';
import { eventLabel, tagInput } from './pickers.js';
import './strings.js';

export function tagsSlot({ item, detail, api, scope, refresh }) {
  const editor = hasRole('editor');
  const tags = [...(detail?.tags ?? [])].sort((a, b) => a.path.localeCompare(b.path));
  const id = detail?.id ?? item?.id;
  const chips = h('ul', { class: 'tag-chips list-plain', 'aria-label': t('tags.title') });
  const done = async () => {
    invalidateTags({ counts: true });
    bus.emit('media:changed', { ids: [id] });
    await refresh();
  };
  for (const tg of tags) {
    chips.append(h('li', { class: 'tag-chip', dataset: { tagId: tg.id } },
      h('a', { href: `/tags/${tg.id}`, title: tg.path }, tg.name),
      editor ? h('button', {
        type: 'button',
        class: 'tag-chip-remove',
        'aria-label': t('tags.chip.remove', { name: tg.path }),
        title: t('tags.chip.remove', { name: tg.path }),
        on: {
          click: async (e) => {
            e.currentTarget.disabled = true;
            try {
              await api.post(`/tags/${tg.id}/detach`, { media: [id] });
              await done();
            } catch (err) {
              toastError(err);
            }
          },
        },
      }, icon('close')) : null));
  }
  const parts = [h('h3', null, t('tags.title')), tags.length ? chips : h('p', { class: 'muted small' }, t('tags.chip.none'))];
  if (editor) {
    const input = tagInput({
      api,
      allowCreate: true,
      label: t('tags.chip.add'),
      placeholder: t('tags.chip.add'),
      exclude: () => new Set(tags.map((x) => x.id)),
      onPick: async (tag) => {
        await api.post(`/tags/${tag.id}/attach`, { media: [id] });
        await done();
      },
    });
    scope?.add(() => input.destroy());
    parts.push(input.el);
  }
  return h('section', { class: 'viewer-section info-slot info-tags', dataset: { slot: 'tags' } }, parts);
}

export function eventSlot({ item, detail, api, refresh }) {
  const editor = hasRole('editor');
  const ev = detail?.event ?? null;
  const id = detail?.id ?? item?.id;
  const body = ev
    ? h('p', null, h('a', { href: `/events/${ev.id}` }, eventLabel(ev)))
    : h('p', { class: 'muted small' }, t('events.viewer.none'));
  const actions = editor ? h('div', { class: 'row' },
    h('button', {
      type: 'button',
      class: 'small',
      dataset: { action: 'viewer-move-event' },
      on: {
        click: async () => {
          try {
            if (await moveToEvent(api, [id], { exclude: ev ? [ev.id] : [] })) await refresh();
          } catch (e) {
            toastError(e);
          }
        },
      },
    }, ev ? t('events.viewer.change') : t('events.viewer.add')),
    ev ? h('button', {
      type: 'button',
      class: 'small',
      on: {
        click: async () => {
          try {
            await removeFromEvent(api, [id]);
            await refresh();
          } catch (e) {
            toastError(e);
          }
        },
      },
    }, t('events.viewer.remove')) : null) : null;
  return h('section', { class: 'viewer-section info-slot info-event', dataset: { slot: 'event' } }, h('h3', null, t('events.viewer.title')), body, actions);
}
