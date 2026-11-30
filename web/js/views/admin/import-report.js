// /admin/import — the report of the last Shotwell import (GET /admin/import-report;
// 404 until `gallery import-shotwell` has run).

import { ApiError } from '../../core/api.js';
import { h } from '../../core/dom.js';
import { formatDateTime, formatNumber, formatRelative } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { dataTable } from '../../core/ui/table.js';
import { adminHeader } from './common.js';

/** [key, number] rows of the report's `counts` object (nested objects flattened). */
function countRows(counts, prefix = '') {
  if (!counts || typeof counts !== 'object' || Array.isArray(counts)) return [];
  const out = [];
  for (const [k, v] of Object.entries(counts)) {
    const key = prefix ? `${prefix}.${k}` : k;
    if (typeof v === 'number') out.push({ key, value: v });
    else out.push(...countRows(v, key));
  }
  return out;
}

export default async function ImportReportView(ctx) {
  let report = null;
  try {
    report = await ctx.api.get('/admin/import-report');
  } catch (e) {
    if (!(e instanceof ApiError && e.status === 404)) throw e;
  }
  const head = adminHeader(ctx);
  if (!report) {
    return h('section', { class: 'view view-admin view-import-report' }, head,
      h('div', { class: 'card', dataset: { testid: 'import-none' } }, h('p', { class: 'muted' }, t('admin.import.none'))));
  }
  const rows = countRows(report.report?.counts);
  const table = dataTable({
    caption: t('admin.import.counts'),
    empty: '—',
    columns: [
      { label: t('admin.import.what'), render: (r) => h('span', { class: 'mono' }, r.key) },
      { label: t('admin.import.count'), num: true, render: (r) => formatNumber(r.value) },
    ],
  });
  table.setRows(rows);
  return h('section', { class: 'view view-admin view-import-report' }, head,
    h('section', { class: 'card stack', dataset: { testid: 'import-report' } },
      h('h2', null, t('admin.import.title')),
      h('dl', { class: 'kv' },
        h('dt', null, t('admin.import.finished')),
        h('dd', { title: formatDateTime(report.finished_at) }, `${formatDateTime(report.finished_at)} (${formatRelative(report.finished_at)})`)),
      h('h3', null, t('admin.import.summary')),
      h('pre', { class: 'import-summary' }, report.summary ?? ''),
      rows.length ? table.el : null,
      h('details', null,
        h('summary', null, t('admin.import.full')),
        h('pre', { class: 'json import-json' }, JSON.stringify(report.report ?? null, null, 2)))));
}
