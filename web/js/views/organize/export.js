// Export a selection as a zip: POST /export/tickets prepares the export and returns
// a single-use URL (valid for a minute); following it lets the browser stream the
// archive straight to disk (Content-Disposition: attachment), whatever its size.
//
// "Current version" options follow Shotwell's export dialog: a format (the current
// file as is, or JPEG / PNG / TIFF / BMP), a size constraint (original size, longest
// edge, width or height in pixels), JPEG quality, and whether the photo's metadata is
// written into the files.

import { request } from '../../core/api.js';
import { scope } from '../../core/component.js';
import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { openDialog } from '../../core/ui/dialog.js';
import { field } from '../../core/ui/form.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { followExportTicket } from '../../media/actions.js';
import './strings.js';

/** Export formats ('' sends the current file as is unless it must be rendered). */
const FORMATS = ['', 'jpeg', 'png', 'tiff', 'bmp'];
/** Size constraints and the option each one sets. */
const CONSTRAINTS = { original: null, edge: 'max_dimension', width: 'max_width', height: 'max_height' };
/** Largest pixel bound the server accepts. */
const MAX_PIXELS = 65535;
/** Formats that cannot carry metadata. */
const NO_METADATA = new Set(['tiff', 'bmp']);

/**
 * The `options` of an export request from the dialog's values: rendering options
 * and metadata only for `current` (originals go out unchanged), quality only for JPEG,
 * metadata only where it can be written.
 */
export function exportOptions({ variant, format, constraint, pixels, quality, metadata }) {
  if (variant !== 'current') return { variant };
  const options = { variant };
  if (format) options.format = format;
  const bound = CONSTRAINTS[constraint];
  if (bound) options[bound] = Math.max(1, Math.min(MAX_PIXELS, Math.round(Number(pixels)) || 1));
  if (format === 'jpeg') options.quality = Math.max(1, Math.min(100, Math.round(Number(quality)) || 90));
  options.include_metadata = !!metadata && !NO_METADATA.has(format);
  return options;
}

/** Opens the export dialog for `ids`; resolves when it closes. */
export function exportDialog({ ids }) {
  const d = openDialog({
    title: t('export.title', { count: ids.length }),
    content: (close) => {
      const s = scope();
      const variant = field({
        label: t('export.variant'), name: 'variant', type: 'select', value: 'original',
        options: [{ value: 'original', label: t('export.variant.original') }, { value: 'current', label: t('export.variant.current') }],
      });
      const format = field({
        label: t('export.format'), name: 'format', type: 'select', value: '',
        options: FORMATS.map((v) => ({ value: v, label: t(`export.format.${v || 'current'}`) })),
      });
      const constraint = field({
        label: t('export.constraint'), name: 'constraint', type: 'select', value: 'original',
        options: Object.keys(CONSTRAINTS).map((v) => ({ value: v, label: t(`export.constraint.${v}`) })),
      });
      const pixels = field({
        label: t('export.pixels'), name: 'pixels', type: 'number', value: 2048, required: true,
        attrs: { min: 1, max: MAX_PIXELS, step: 1 },
      });
      const quality = field({ label: t('export.quality'), name: 'quality', type: 'number', value: 90, required: true, attrs: { min: 1, max: 100, step: 1 } });
      const meta = field({
        label: t('export.includeMetadata'), name: 'include_metadata', type: 'checkbox', value: true,
        hint: t('export.metadata.hint'),
      });
      const metaHint = meta.el.querySelector('.hint');
      const currentOnly = h('div', { class: 'stack export-current' }, format.el, constraint.el, pixels.el, quality.el);
      // Inactive controls are hidden and disabled: a disabled control is not
      // validated, so a stale out-of-range value cannot block the export.
      const sync = () => {
        const current = variant.input.value === 'current';
        currentOnly.hidden = !current;
        pixels.el.hidden = constraint.input.value === 'original';
        pixels.input.disabled = !current || pixels.el.hidden;
        quality.el.hidden = format.input.value !== 'jpeg';
        quality.input.disabled = !current || quality.el.hidden;
        const noMeta = NO_METADATA.has(format.input.value);
        meta.input.disabled = !current || noMeta;
        const hint = !current ? 'export.metadata.original' : noMeta ? 'export.metadata.none' : 'export.metadata.hint';
        if (metaHint) metaHint.textContent = t(hint);
      };
      for (const f of [variant, format, constraint]) f.input.addEventListener('change', sync);
      sync();
      const progress = h('p', { class: 'muted small', role: 'status' });
      const controller = new AbortController();
      s.add(() => controller.abort());
      const go = h('button', { type: 'submit', class: 'primary', dataset: { action: 'export-go' } }, t('export.start'));
      const form = h('form', {
        class: 'form stack',
        on: {
          submit: async (e) => {
            e.preventDefault();
            if (!form.reportValidity()) return;
            const options = exportOptions({
              variant: variant.input.value,
              format: format.input.value,
              constraint: constraint.input.value,
              pixels: pixels.input.value,
              quality: quality.input.value,
              metadata: meta.input.checked,
            });
            go.disabled = true;
            go.classList.add('busy');
            progress.textContent = t('export.preparing');
            try {
              const ticket = await request('POST', '/export/tickets', { body: { media: ids, options }, signal: controller.signal });
              followExportTicket(ticket.url);
              toast(t('export.started'), { type: 'success' });
              close(true);
            } catch (err) {
              if (err?.name !== 'AbortError') {
                progress.textContent = '';
                toastError(err);
              }
            } finally {
              go.disabled = false;
              go.classList.remove('busy');
            }
          },
        },
      }, variant.el, currentOnly, meta.el,
      progress,
      h('div', { class: 'dialog-actions' }, h('button', { type: 'button', on: { click: () => close(null) } }, t('common.cancel')), go));
      return s.component(form);
    },
  });
  return d.result;
}
