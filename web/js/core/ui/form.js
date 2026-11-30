// Form helpers.
//
//   const name = field({ label: t('settings.displayName'), name: 'display_name', value: user.display_name, required: true });
//   const form = h('form', { class: 'form' }, name.el, formError(), h('div', { class: 'form-actions' }, submitButton(t('common.save'))));
//   bindForm(form, async (values) => {
//     await ctx.api.patch('/account', { display_name: values.display_name });
//     toast(t('settings.saved'));
//   });
//
// bindForm: prevents the native submit, validates (browser constraint validation),
// disables the submit button and marks it busy while the handler runs, and shows
// errors in the form's .form-error region (role="alert"). The handler receives the
// values as a plain object (checkboxes → booleans).

import { h, uid, focus } from '../dom.js';
import { errorMessage } from '../errors.js';

/**
 * A labelled input. Returns { el, input }.
 * @param {object} o
 * @param {string} o.label
 * @param {string} o.name
 * @param {string} [o.type='text']  any input type, or "select" / "textarea"
 * @param {any} [o.value]
 * @param {boolean} [o.required]
 * @param {string} [o.autocomplete]
 * @param {string} [o.hint]
 * @param {Array<{value: string, label: string}>} [o.options]  for type "select"
 * @param {object} [o.attrs] extra attributes for the input
 */
export function field({ label, name, type = 'text', value, required = false, autocomplete, hint, options, attrs = {} }) {
  const id = uid(`f-${name}`);
  const hintId = hint ? `${id}-hint` : undefined;
  let input;
  const common = { id, name, required, 'aria-describedby': hintId, ...attrs };
  if (type === 'select') {
    input = h('select', common, (options ?? []).map((o) => h('option', { value: o.value, selected: String(o.value) === String(value) }, o.label)));
  } else if (type === 'textarea') {
    input = h('textarea', { ...common, value: value ?? '' });
  } else if (type === 'checkbox') {
    input = h('input', { ...common, type, checked: !!value });
    return {
      el: h('div', { class: 'field-inline' }, input, h('label', { for: id }, label), hint && h('span', { id: hintId, class: 'hint' }, hint)),
      input,
    };
  } else {
    input = h('input', { ...common, type, value: value ?? '', autocomplete });
  }
  return {
    el: h('div', { class: 'field' }, h('label', { for: id }, label), input, hint && h('div', { id: hintId, class: 'hint' }, hint)),
    input,
  };
}

/** The region where bindForm shows errors (put it above the actions). */
export function formError() {
  return h('div', { class: 'form-error', role: 'alert', hidden: true });
}

/** A submit button. */
export function submitButton(label, { primary = true, danger = false } = {}) {
  return h('button', { type: 'submit', class: [primary && 'primary', danger && 'danger'] }, label);
}

/** Collects the named controls of a form as a plain object. */
export function formValues(form) {
  const out = {};
  for (const el of form.elements) {
    if (!el.name || el.disabled) continue;
    if (el.type === 'checkbox') out[el.name] = el.checked;
    else if (el.type === 'radio') {
      if (el.checked) out[el.name] = el.value;
    } else if (el.type !== 'submit' && el.type !== 'button') out[el.name] = el.value;
  }
  return out;
}

/** Shows (or with null hides) an error message in the form's .form-error region. */
export function setFormError(form, message) {
  let region = form.querySelector('.form-error');
  if (!region) {
    region = formError();
    form.prepend(region);
  }
  region.textContent = message ?? '';
  region.hidden = !message;
}

/** Sets the busy state of a form: disables submit buttons and marks them busy. */
export function setBusy(form, busy) {
  form.setAttribute('aria-busy', busy ? 'true' : 'false');
  for (const b of form.querySelectorAll('button[type="submit"], button:not([type])')) {
    b.disabled = busy;
    b.classList.toggle('busy', busy);
  }
}

/**
 * Wires a form's submit to an async handler (see the module docs).
 * The handler may return false to keep the form busy-free without clearing errors.
 * @returns {() => void} unbind
 */
export function bindForm(form, handler) {
  form.noValidate = false;
  let running = false;
  const onSubmit = async (e) => {
    e.preventDefault();
    if (running) return;
    if (!form.checkValidity()) {
      form.reportValidity();
      return;
    }
    running = true;
    setFormError(form, null);
    setBusy(form, true);
    try {
      await handler(formValues(form), e);
    } catch (err) {
      if (err?.name !== 'AbortError') {
        setFormError(form, errorMessage(err));
        const firstInput = form.querySelector('input:not([type="hidden"]), select, textarea');
        if (firstInput && err?.code === 'validation_failed') focus(firstInput);
      }
    } finally {
      running = false;
      if (form.isConnected) setBusy(form, false);
    }
  };
  form.addEventListener('submit', onSubmit);
  return () => form.removeEventListener('submit', onSubmit);
}

/**
 * Keeps `confirm` invalid (custom validity `message`) while its value differs from
 * `original`; re-checked when either input changes.
 */
export function requireMatch(original, confirm, message) {
  const check = () => confirm.setCustomValidity(confirm.value === original.value ? '' : message);
  original.addEventListener('input', check);
  confirm.addEventListener('input', check);
  check();
}

/**
 * Runs an async action from a button: disables it and marks it busy meanwhile.
 * Errors are returned to the caller (re-thrown).
 */
export async function withBusy(button, fn) {
  button.disabled = true;
  button.classList.add('busy');
  try {
    return await fn();
  } finally {
    button.disabled = false;
    button.classList.remove('busy');
  }
}
