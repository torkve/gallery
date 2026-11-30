// /admin/status — server, database and storage status; face recognition models
// (configured and loaded) and progress.

import { h, replace } from '../../core/dom.js';
import { formatBytes, formatDateTime, formatDuration, formatNumber, formatRelative } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { icon } from '../../core/icons.js';
import { withBusy } from '../../core/ui/form.js';
import { toastError } from '../../core/ui/toast.js';
import { adminHeader } from './common.js';

function stat(label, value, extra) {
  return h('div', { class: 'stat' }, h('div', { class: 'stat-label' }, label), h('div', { class: 'stat-value' }, value), extra ? h('div', { class: 'muted small' }, extra) : null);
}

export default async function StatusView(ctx) {
  const body = h('div', { class: 'stack' });

  async function load() {
    const s = await ctx.api.get('/admin/status');
    replace(body,
      h('div', { class: 'stat-grid' },
        stat(t('admin.status.version'), s.version),
        stat(t('admin.status.uptime'), formatDuration(s.uptime_s)),
        stat(t('admin.status.media'), formatNumber(s.media_count)),
        stat(t('admin.status.offline'), formatNumber(s.offline_count)),
        stat(t('admin.status.trash'), formatNumber(s.trash_count)),
        stat(t('admin.status.jobsQueued'), formatNumber(s.jobs_queued)),
        stat(t('admin.status.dbSize'), formatBytes(s.db_size_bytes), t('admin.status.wal', { size: formatBytes(s.wal_size_bytes) })),
        stat(t('admin.status.free'), formatBytes(s.library_free_bytes)),
        stat(t('admin.status.staging'), formatBytes(s.staging_bytes)),
        stat(t('admin.status.lastBackup'), s.last_backup_at ? formatRelative(s.last_backup_at) : t('common.never'), s.last_backup_at ? formatDateTime(s.last_backup_at) : null)),
      s.faces ? facesCard(s.faces) : null,
      h('section', { class: 'card' },
        h('h2', null, t('admin.status.schema')),
        h('dl', { class: 'kv' }, (s.schema ?? []).flatMap((v) => [h('dt', { class: 'mono' }, v.namespace), h('dd', null, String(v.version))]))));
  }

  /** Face pipeline: the models the server has loaded (vs configured) and progress. */
  function facesCard(f) {
    const loaded = f.loaded ?? null;
    const model = (configured, running) => {
      if (!running) return h('span', { class: 'mono' }, configured);
      return [h('span', { class: 'mono' }, running), running !== configured ? h('span', { class: 'muted small' }, ` (${t('admin.status.facesConfigured', { id: configured })})`) : null];
    };
    const pct = f.photos ? ` (${Math.floor((f.scanned / f.photos) * 100)}%)` : '';
    return h('section', { class: 'card', dataset: { testid: 'status-faces' } },
      h('h2', null, t('admin.status.faces')),
      h('dl', { class: 'kv' },
        h('dt', null, t('admin.status.facesEngine')),
        h('dd', null, h('span', { class: ['badge', f.engine_loaded ? 'badge-success' : 'badge-danger'] }, f.engine_loaded ? t('admin.status.facesLoaded') : t('admin.status.facesNotLoaded'))),
        h('dt', null, t('admin.status.facesDetector')),
        h('dd', { dataset: { testid: 'faces-detector' } }, model(f.detector, loaded?.detector)),
        h('dt', null, t('admin.status.facesRecognizer')),
        h('dd', { dataset: { testid: 'faces-recognizer' } }, model(f.recognizer, loaded?.recognizer)),
        loaded?.loaded_at ? [h('dt', null, t('admin.status.facesLoadedAt')), h('dd', { title: formatDateTime(loaded.loaded_at) }, formatRelative(loaded.loaded_at))] : null,
        h('dt', null, t('admin.status.facesScanned')),
        h('dd', null, `${formatNumber(f.scanned)} / ${formatNumber(f.photos)}${pct}`),
        h('dt', null, t('admin.status.facesUnreadable')),
        h('dd', null, formatNumber(f.unreadable)),
        h('dt', null, t('admin.status.facesJobs')),
        h('dd', null, t('admin.status.facesJobsValue', { pending: formatNumber(f.jobs_pending), failed: formatNumber(f.jobs_failed) })),
        h('dt', null, t('admin.status.facesFaces')),
        h('dd', null, formatNumber(f.faces)),
        h('dt', null, t('admin.status.facesEmbedded')),
        h('dd', null, formatNumber(f.embedded)),
        h('dt', null, t('admin.status.facesPeople')),
        h('dd', null, formatNumber(f.people)),
        h('dt', null, t('admin.status.facesSuggestions')),
        h('dd', null, formatNumber(f.suggestions)),
        h('dt', null, t('admin.status.facesClusters')),
        h('dd', null, formatNumber(f.clusters))));
  }

  await load();
  const refresh = h('button', { type: 'button' }, icon('refresh'), t('common.refresh'));
  refresh.addEventListener('click', () => withBusy(refresh, () => load().catch(toastError)));
  return h('section', { class: 'view view-admin' }, adminHeader(ctx), h('div', { class: 'row' }, refresh), body);
}
