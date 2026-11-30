// /admin/jobs — per-kind summary, a filtered job listing with Retry (failed /
// cancelled) and Cancel (queued) per job, and "Rescan library" (POST
// /admin/reconcile). Filters live in the query string (?state=failed&kind=transcode)
// so the view implements update(ctx) and refreshes in place when they change.

import { h, replace } from '../../core/dom.js';
import { formatDateTime, formatNumber } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { field, withBusy } from '../../core/ui/form.js';
import { dataTable, loadMoreButton } from '../../core/ui/table.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { adminHeader } from './common.js';

const STATES = ['queued', 'running', 'failed', 'done', 'cancelled'];

export default async function JobsView(ctx) {
  const summaryBox = h('div');
  const listBox = h('div', { dataset: { testid: 'jobs-list' } });
  const filters = h('div', { class: 'row filters' });

  const summaryTable = () => dataTable({
    caption: t('admin.jobs.summary'),
    empty: t('admin.jobs.noKinds'),
    columns: [
      { label: t('admin.jobs.kind'), render: (k) => h('span', { class: 'mono' }, k.kind) },
      ...['queued', 'running', 'failed', 'done'].map((st) => ({
        label: t(`jobState.${st}`),
        num: true,
        render: (k) => (k[st] ? h('a', { href: `/admin/jobs?state=${st}&kind=${encodeURIComponent(k.kind)}` }, formatNumber(k[st])) : '0'),
      })),
    ],
  });

  /** POST /admin/jobs/{id}/retry|cancel; the row shows the job as it is now. */
  async function jobAction(table, j, op, button) {
    await withBusy(button, async () => {
      try {
        const next = await ctx.api.post(`/admin/jobs/${j.id}/${op}`, {});
        table.updateRow(next);
        toast(t(op === 'retry' ? 'admin.jobs.retried' : 'admin.jobs.cancelled', { id: j.id }), { type: 'success' });
      } catch (e) {
        toastError(e);
      }
    });
  }

  const jobsTable = () => {
    const table = dataTable({
      caption: t('admin.jobs.list'),
      empty: t('admin.jobs.empty'),
      rowKey: (j) => j.id,
      columns: [
        { label: 'ID', num: true, render: (j) => String(j.id) },
        { label: t('admin.jobs.kind'), render: (j) => h('span', { class: 'mono' }, j.kind) },
        { label: t('admin.jobs.key'), render: (j) => h('span', { class: 'mono break' }, j.key) },
        { label: t('admin.jobs.state'), render: (j) => h('span', { class: ['badge', j.state === 'failed' && 'badge-danger', j.state === 'running' && 'badge-accent', j.state === 'done' && 'badge-success'] }, t(`jobState.${j.state}`)) },
        { label: t('admin.jobs.attempts'), num: true, render: (j) => String(j.attempts) },
        { label: t('admin.jobs.runAfter'), render: (j) => formatDateTime(j.run_after) },
        { label: t('admin.jobs.updated'), render: (j) => formatDateTime(j.updated_at) },
        { label: t('admin.jobs.error'), render: (j) => (j.error ? h('span', { class: 'break small' }, j.error) : '—') },
        {
          label: '',
          srLabel: t('admin.jobs.actions'),
          actions: true,
          render: (j) => {
            const op = j.state === 'failed' || j.state === 'cancelled' ? 'retry' : j.state === 'queued' ? 'cancel' : null;
            if (!op) return '';
            const b = h('button', { type: 'button', class: ['small', op === 'cancel' && 'danger'], dataset: { action: `job-${op}`, jobId: j.id }, 'aria-label': `${t(`admin.jobs.${op}`)}: ${j.id}` }, t(`admin.jobs.${op}`));
            b.addEventListener('click', () => jobAction(table, j, op, b));
            return b;
          },
        },
      ],
    });
    return table;
  };

  async function load(c) {
    const state = c.query.get('state') ?? '';
    const kind = c.query.get('kind') ?? '';
    const query = { limit: 100, state: state || undefined, kind: kind || undefined };
    // The first page also carries the summary.
    const first = await c.api.get('/admin/jobs', { query });
    const sum = summaryTable();
    sum.setRows(first.summary ?? []);
    replace(summaryBox, sum.el);

    const jobs = jobsTable();
    jobs.setRows(first.items ?? []);
    let cursor = first.next;
    const more = loadMoreButton({
      label: t('common.loadMore'),
      onClick: (button) => withBusy(button, async () => {
        try {
          const page = await c.api.get('/admin/jobs', { query: { ...query, cursor } });
          jobs.appendRows(page.items ?? []);
          cursor = page.next;
          more.setVisible(!!cursor);
        } catch (e) {
          toastError(e);
        }
      }),
    });
    more.setVisible(!!cursor);
    replace(listBox, jobs.el, more.el);
    listBox.dataset.loaded = `${state}|${kind}`;

    // The filter controls stay in place (keyboard focus survives a filter change);
    // only their values and the kind options follow the data.
    stateSel.input.value = state;
    const kinds = (first.summary ?? []).map((k) => k.kind);
    if (kind && !kinds.includes(kind)) kinds.push(kind);
    replace(kindSel.input, h('option', { value: '' }, t('common.all')), kinds.map((k) => h('option', { value: k }, k)));
    kindSel.input.value = kind;
    lastCtx = c;
  }

  let lastCtx = ctx;
  const stateSel = field({ label: t('admin.jobs.state'), name: 'state', type: 'select', value: '', options: [{ value: '', label: t('common.all') }, ...STATES.map((s) => ({ value: s, label: t(`jobState.${s}`) }))] });
  const kindSel = field({ label: t('admin.jobs.kind'), name: 'kind', type: 'select', value: '', options: [] });
  const apply = () => {
    const q = new URLSearchParams();
    if (stateSel.input.value) q.set('state', stateSel.input.value);
    if (kindSel.input.value) q.set('kind', kindSel.input.value);
    const qs = q.toString();
    ctx.navigate(`/admin/jobs${qs ? `?${qs}` : ''}`);
  };
  stateSel.input.addEventListener('change', apply);
  kindSel.input.addEventListener('change', apply);
  const refresh = h('button', { type: 'button' }, icon('refresh'), t('common.refresh'));
  refresh.addEventListener('click', () => withBusy(refresh, () => load(lastCtx).catch(toastError)));
  const rescan = h('button', { type: 'button', dataset: { action: 'reconcile' }, title: t('admin.jobs.rescanHint') }, t('admin.jobs.rescan'));
  rescan.addEventListener('click', () => withBusy(rescan, async () => {
    try {
      const res = await ctx.api.post('/admin/reconcile', {});
      toast(t('admin.jobs.rescanQueued', { id: res.job?.id ?? '?' }), { type: 'success' });
      await load(lastCtx);
    } catch (e) {
      toastError(e);
    }
  }));
  filters.append(stateSel.el, kindSel.el, refresh, rescan);

  await load(ctx);

  return {
    el: h('section', { class: 'view view-admin' },
      adminHeader(ctx),
      h('h2', null, t('admin.jobs.summary')),
      summaryBox,
      h('h2', null, t('admin.jobs.list')),
      filters,
      listBox),
    update: async (c) => {
      await load(c);
      return true;
    },
  };
}
