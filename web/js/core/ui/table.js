// Data tables that turn into stacked cards on phones (css: table.data.responsive).
//
//   const table = dataTable({
//     caption: t('admin.users.title'),            // visually hidden caption (a11y)
//     columns: [
//       { label: t('admin.users.username'), render: (u) => u.user.username },
//       { label: t('admin.users.devices'), render: (u) => u.device_count, num: true },
//       { label: '', render: (u) => actionsFor(u), actions: true },
//     ],
//     empty: t('admin.users.empty'),
//   });
//   table.setRows(items);      // or table.appendRows(more)
//
// `render` returns text, a Node, or an array of them (never markup strings).

import { h, append } from '../dom.js';

/** A load-more footer bound to a pager (api.createPager). */
export function loadMoreButton({ label, onClick }) {
  const button = h('button', { type: 'button', on: { click: () => onClick(button) } }, label);
  const el = h('div', { class: 'table-footer' }, button);
  return { el, button, setVisible: (v) => { el.hidden = !v; } };
}

export function dataTable({ columns, caption, empty, rowKey, rowClass }) {
  const tbody = h('tbody');
  const emptyRow = h('tr', { class: 'empty-row' }, h('td', { colspan: String(columns.length), class: 'empty' }, empty ?? ''));
  const table = h('table', { class: 'data responsive' },
    caption ? h('caption', { class: 'visually-hidden' }, caption) : null,
    h('thead', null, h('tr', null, columns.map((c) =>
      h('th', { scope: 'col', class: [c.num && 'num'] }, c.label ? c.label : h('span', { class: 'visually-hidden' }, c.srLabel ?? '')),
    ))),
    tbody,
  );
  let count = 0;

  function row(item) {
    const tr = h('tr', { class: rowClass?.(item), dataset: rowKey ? { key: rowKey(item) } : undefined });
    for (const c of columns) {
      const td = h('td', { class: [c.num && 'num', c.actions && 'actions', c.class], 'data-label': c.label || undefined });
      append(td, c.render(item));
      tr.append(td);
    }
    return tr;
  }

  function sync() {
    if (count === 0) tbody.replaceChildren(emptyRow);
    else emptyRow.remove();
  }
  sync();

  return {
    el: h('div', { class: 'table-wrap' }, table),
    setRows(items) {
      count = items.length;
      tbody.replaceChildren(...items.map(row));
      sync();
    },
    appendRows(items) {
      if (!items.length) return;
      if (count === 0) tbody.replaceChildren();
      count += items.length;
      tbody.append(...items.map(row));
      sync();
    },
    /** Replaces the row whose rowKey equals rowKey(item). */
    updateRow(item) {
      if (!rowKey) return;
      const key = String(rowKey(item));
      const old = Array.from(tbody.rows).find((r) => r.dataset.key === key);
      if (old) old.replaceWith(row(item));
    },
    /** Removes the row with the given key. */
    removeRow(key) {
      const old = Array.from(tbody.rows).find((r) => r.dataset.key === String(key));
      if (old) {
        old.remove();
        count -= 1;
        sync();
      }
    },
    get count() {
      return count;
    },
  };
}
