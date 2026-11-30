// Editor dialogs: adjust date/time (PATCH taken_at), RAW developer (PATCH developer),
// upload an externally edited version (POST /media/{id}/versions), choose the shown
// version (PATCH current_file).

import { h, uid } from '../../core/dom.js';
import { formatDateTime } from '../../core/format.js';
import { t } from '../../core/i18n.js';
import { openDialog } from '../../core/ui/dialog.js';
import { bindForm, field, formError, submitButton } from '../../core/ui/form.js';
import { toast } from '../../core/ui/toast.js';
import { setCurrentFile, versionFiles } from '../../media/actions.js';
import '../../media/strings.js';
import './strings.js';

/** UTC offsets offered (minutes), −12:00 … +14:00 in quarter hours where used. */
const OFFSETS = [-720, -660, -600, -570, -540, -480, -420, -360, -300, -240, -210, -180, -120, -60, 0, 60, 120, 180, 210, 240, 270, 300, 330, 345, 360, 390, 420, 480, 525, 540, 570, 600, 630, 660, 720, 765, 780, 840];

function offsetLabel(min) {
  const sign = min < 0 ? '−' : '+';
  const a = Math.abs(min);
  return `UTC${sign}${String(Math.floor(a / 60)).padStart(2, '0')}:${String(a % 60).padStart(2, '0')}`;
}

/**
 * Asks for a new capture time and saves it. Resolves to the updated MediaDetail or null.
 * `ids` > 1 uses the bulk `set_taken_at` operation.
 */
export function dateTimeDialog({ api, detail, ids }) {
  const many = ids && ids.length > 1;
  const local = detail?.taken_at?.local ?? '';
  const offset = detail?.taken_at?.offset_min;
  const offsets = OFFSETS.includes(offset) || offset === null || offset === undefined ? OFFSETS : [...OFFSETS, offset].sort((a, b) => a - b);
  let result = null;
  const d = openDialog({
    title: t('editor.date.title'),
    content: (close) => {
      const when = field({ label: t('editor.date.local'), name: 'local', type: 'datetime-local', value: local, required: true, attrs: { step: '1' } });
      const tz = field({
        label: t('editor.date.offset'), name: 'offset', type: 'select',
        value: offset === null || offset === undefined ? '' : String(offset),
        options: [{ value: '', label: t('editor.date.offsetUnknown') }, ...offsets.map((m) => ({ value: String(m), label: offsetLabel(m) }))],
      });
      const form = h('form', { class: 'form', dataset: { form: 'taken-at' } },
        h('p', { class: 'muted small' }, local ? t('editor.date.current', { value: formatDateTime(detail.taken_at.utc) }) : t('editor.date.unknown')),
        when.el, tz.el, formError(),
        h('div', { class: 'form-actions' }, submitButton(t('common.save'))));
      bindForm(form, async (v) => {
        let value = v.local;
        if (/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/.test(value)) value += ':00';
        const taken = { local: value };
        if (v.offset !== '') taken.offset_min = Number(v.offset);
        if (many) {
          await api.post('/media/bulk', { media: ids, op: 'set_taken_at', args: { taken_at: taken } });
          result = { ids };
        } else {
          result = await api.patch(`/media/${detail.id}`, { taken_at: taken });
        }
        toast(t('editor.date.saved'), { type: 'success' });
        close(true);
      });
      return form;
    },
  });
  return d.result.then(() => result);
}

/** RAW developers that apply to this item (from its files). */
export function developersFor(detail) {
  if (detail.format !== 'raw') return [];
  const files = detail.files ?? [];
  const out = [];
  if (files.some((f) => f.role === 'raw_development' && (f.developer ?? 'shotwell') === 'shotwell')) out.push('shotwell');
  if (files.some((f) => f.developer === 'camera' || (f.role === 'raw_development' && f.developer === 'camera'))) out.push('camera');
  out.push('embedded');
  if (detail.developer && !out.includes(detail.developer)) out.unshift(detail.developer);
  return out;
}

/** Choose the RAW developer. Resolves to the updated MediaDetail or null. */
export function developerDialog({ api, detail }) {
  const options = developersFor(detail);
  let result = null;
  const d = openDialog({
    title: t('editor.dev.title'),
    content: (close) => {
      const form = h('form', { class: 'form', dataset: { form: 'developer' } },
        h('p', { class: 'muted small' }, t('editor.dev.hint')),
        h('fieldset', { class: 'stack' }, options.map((o) => {
          const id = uid('dev-opt');
          return h('div', { class: 'field-inline' },
            h('input', { type: 'radio', id, name: 'developer', value: o, checked: (detail.developer ?? 'camera') === o }),
            h('label', { for: id }, t(`editor.dev.${o}`)));
        })),
        formError(),
        h('div', { class: 'form-actions' }, submitButton(t('common.save'))));
      bindForm(form, async (v) => {
        if (!v.developer || v.developer === detail.developer) {
          close(false);
          return;
        }
        result = await api.patch(`/media/${detail.id}`, { developer: v.developer });
        toast(t('editor.dev.saved'), { type: 'success' });
        close(true);
      });
      return form;
    },
  });
  return d.result.then(() => result);
}

/** Upload an externally edited version. Resolves to the MediaFileInfo or null. */
export function versionDialog({ api, detail }) {
  let result = null;
  let uploaded = null; // the File `result` came from
  const d = openDialog({
    title: t('editor.version.title'),
    content: (close) => {
      const file = field({ label: t('editor.version.file'), name: 'file', type: 'file', required: true, attrs: { accept: 'image/*' } });
      const show = field({ label: t('editor.version.show'), name: 'show', type: 'checkbox', value: true });
      const form = h('form', { class: 'form', dataset: { form: 'version' } },
        h('p', { class: 'muted small' }, t('editor.version.body')),
        file.el, show.el, formError(),
        h('div', { class: 'form-actions' }, submitButton(t('editor.version.upload'))));
      bindForm(form, async () => {
        const f = file.input.files?.[0];
        if (!f) return;
        // This file uploaded already (only showing it failed): no second copy.
        if (!result || uploaded !== f) {
          result = await api.post(`/media/${detail.id}/versions`, f, { query: { file_name: f.name } });
          uploaded = f;
        }
        if (show.input.checked && !result.current && Number.isInteger(result.id)) {
          await setCurrentFile(api, detail.id, result.id);
          result = { ...result, current: true };
        }
        toast(t('editor.version.done'), { type: 'success' });
        close(true);
      });
      return form;
    },
  });
  return d.result.then(() => result);
}

/** The versions an item can show (master, edited versions, RAW developments). */
export function versionChoices(detail) {
  return versionFiles(detail);
}

const ROLE_KEYS = { master: 'media.file.master', raw_development: 'media.file.rawDevelopment', edited: 'media.file.edited' };

/** Choose the shown version (PATCH current_file). Resolves to the MediaDetail or null. */
export function currentFileDialog({ api, detail }) {
  const files = versionFiles(detail);
  let result = null;
  const d = openDialog({
    title: t('editor.versions.title'),
    content: (close) => {
      const name = uid('version');
      const form = h('form', { class: 'form', dataset: { form: 'current-file' } },
        h('p', { class: 'muted small' }, t('editor.versions.hint')),
        h('fieldset', { class: 'stack' }, files.map((f) => {
          const id = uid('version-opt');
          return h('div', { class: 'field-inline' },
            h('input', { type: 'radio', id, name, value: f.id === null ? 'master' : String(f.id), checked: !!f.current }),
            h('label', { for: id },
              h('strong', null, t(ROLE_KEYS[f.role] ?? 'media.file.other')), ' ',
              h('span', { class: 'mono small' }, f.file_name)));
        })),
        formError(),
        h('div', { class: 'form-actions' }, submitButton(t('common.save'))));
      bindForm(form, async () => {
        const v = form.querySelector(`input[name="${name}"]:checked`)?.value;
        const chosen = files.find((f) => (f.id === null ? 'master' : String(f.id)) === v);
        if (!chosen || chosen.current) {
          close(false);
          return;
        }
        result = await setCurrentFile(api, detail.id, chosen.id);
        toast(t('editor.versions.saved'), { type: 'success' });
        close(true);
      });
      return form;
    },
  });
  return d.result.then(() => result);
}
