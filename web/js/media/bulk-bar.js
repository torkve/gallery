// The selection toolbar of a media grid: count, clear, select all, and every bulk
// action registered in extensions.js that applies to the grid's context.

import { h } from '../core/dom.js';
import { t } from '../core/i18n.js';
import { hasRole } from '../core/session.js';
import { openMenu } from '../core/ui/menu.js';
import { toastError } from '../core/ui/toast.js';
import { scope as newScope } from '../core/component.js';
import { listBulkActions, onExtensionsChanged } from './extensions.js';
import { mediaIcon } from './icons.js';
import './strings.js';

/**
 * Runs a bulk action definition with a grid context ({ ids, api, selection, source,
 * context, apply }). Resolves after the grid applied the result.
 */
export async function runBulkAction(def, c) {
  if (!def || !c.ids.length) return null;
  try {
    return await c.apply(Promise.resolve(def.run(c)));
  } catch (e) {
    toastError(e);
    return null;
  }
}

/** `def.disabled(c)`: shown but not usable (e.g. "Paste" with nothing copied). */
function disabled(def, c) {
  try {
    return def.disabled ? !!def.disabled(c) : false;
  } catch (e) {
    console.error(`bulk action ${def.id}: disabled() failed`, e);
    return true;
  }
}

function visible(def, c) {
  if (def.role && !hasRole(def.role)) return false;
  try {
    return def.available ? !!def.available(c) : true;
  } catch (e) {
    console.error(`bulk action ${def.id}: available() failed`, e);
    return false;
  }
}

/**
 * @param {{ selection: object, source?: object, context: string, makeContext: (ids: number[]) => object,
 *           onSelectAll: () => void }} o
 */
export function createBulkBar({ selection, source, context, makeContext, onSelectAll }) {
  const s = newScope();
  const count = h('span', { class: 'bulk-count', role: 'status', 'aria-live': 'polite' });
  const actionsEl = h('div', { class: 'bulk-actions', role: 'toolbar', 'aria-label': t('media.bulk.toolbar') });
  const el = h('div', { class: 'bulk-bar', hidden: true, dataset: { testid: 'bulk-bar' } },
    h('button', { type: 'button', class: 'icon-button', 'aria-label': t('media.bulk.clear'), title: t('media.bulk.clear'), on: { click: () => selection.clear() } }, mediaIcon('close')),
    count,
    h('button', { type: 'button', class: 'link-button bulk-all', on: { click: () => onSelectAll() } }, t('media.bulk.selectAll')),
    actionsEl);

  let busy = false;
  let lastSig = '';
  function buildActions(force = true) {
    const c = { context, selection, source };
    const defs = listBulkActions().filter((d) => visible(d, c));
    // Rebuild only when the set of applicable actions changed (availability may
    // depend on the selection, e.g. "exactly one item").
    const off = new Set(defs.filter((d) => disabled(d, c)).map((d) => d.id));
    const sig = defs.map((d) => (off.has(d.id) ? `${d.id}!` : d.id)).join(',');
    if (!force && sig === lastSig) return;
    lastSig = sig;
    let group = null;
    const nodes = [];
    for (const def of defs) {
      if (group !== null && def.group !== group) nodes.push(h('span', { class: 'bulk-sep', 'aria-hidden': 'true' }));
      group = def.group;
      const label = t(def.label);
      const btn = h('button', {
        type: 'button',
        class: ['bulk-action', def.danger && 'danger'],
        title: off.has(def.id) && def.disabledHint ? t(def.disabledHint) : label,
        disabled: off.has(def.id),
        dataset: { action: def.id },
        'aria-haspopup': def.menu ? 'menu' : undefined,
        on: {
          click: async () => {
            if (busy) return;
            const ids = selection.ids();
            if (!ids.length) return;
            const ctx = makeContext(ids);
            if (def.menu) {
              const done = (p) => {
                busy = true;
                return ctx.apply(p).catch(toastError).finally(() => {
                  busy = false;
                });
              };
              openMenu(btn, def.menu({ ...ctx, done }));
              return;
            }
            busy = true;
            btn.setAttribute('aria-busy', 'true');
            try {
              await runBulkAction(def, ctx);
            } finally {
              busy = false;
              btn.removeAttribute('aria-busy');
            }
          },
        },
      }, def.icon ? mediaIcon(def.icon) : null, h('span', { class: 'bulk-label' }, label));
      nodes.push(btn);
    }
    actionsEl.replaceChildren(...nodes);
  }

  function sync() {
    const n = selection.size;
    el.hidden = n === 0;
    count.textContent = t('media.selected', { count: n });
    document.documentElement.classList.toggle('has-bulk-bar', n > 0);
  }

  buildActions();
  sync();
  s.add(selection.subscribe(() => {
    sync();
    if (selection.size) buildActions(false);
  }));
  s.add(onExtensionsChanged((kind) => {
    if (kind === 'bulk') buildActions();
  }));
  s.add(() => document.documentElement.classList.remove('has-bulk-bar'));
  return s.component(el);
}
