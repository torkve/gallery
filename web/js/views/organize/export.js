// Export a selection as a zip: POST /export/tickets prepares the export and returns
// a single-use URL (valid for a minute); following it lets the browser stream the
// archive straight to disk (Content-Disposition: attachment), whatever its size.

import { request } from '../../core/api.js';
import { scope } from '../../core/component.js';
import { h } from '../../core/dom.js';
import { t } from '../../core/i18n.js';
import { openDialog } from '../../core/ui/dialog.js';
import { field } from '../../core/ui/form.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { followExportTicket } from '../../media/actions.js';
import './strings.js';

const SIZES = ['', '1024', '2048', '3072', '4096'];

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
      const size = field({
        label: t('export.maxDimension'), name: 'max_dimension', type: 'select', value: '',
        options: SIZES.map((v) => ({ value: v, label: v ? t('export.px', { n: v }) : t('export.fullSize') })),
      });
      const quality = field({ label: t('export.quality'), name: 'quality', type: 'number', value: 90, attrs: { min: 1, max: 100, step: 1 } });
      const meta = field({ label: t('export.includeMetadata'), name: 'include_metadata', type: 'checkbox', value: true });
      const currentOnly = h('div', { class: 'stack export-current' }, size.el, quality.el, meta.el);
      const sync = () => {
        currentOnly.hidden = variant.input.value !== 'current';
      };
      variant.input.addEventListener('change', sync);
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
            const options = { variant: variant.input.value };
            if (options.variant === 'current') {
              if (size.input.value) options.max_dimension = Number(size.input.value);
              options.quality = Math.max(1, Math.min(100, Number(quality.input.value) || 90));
              options.include_metadata = meta.input.checked;
            } else {
              options.include_metadata = false;
            }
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
      }, variant.el, currentOnly,
      progress,
      h('div', { class: 'dialog-actions' }, h('button', { type: 'button', on: { click: () => close(null) } }, t('common.cancel')), go));
      return s.component(form);
    },
  });
  return d.result;
}
