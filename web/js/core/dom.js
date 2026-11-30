// DOM helpers. The rule they enforce: user data reaches the DOM only as text
// (textContent / text nodes) or as attribute values set through the DOM API — never
// as markup. There is no innerHTML anywhere in the client.
//
//   h('button', { class: 'primary', type: 'button', on: { click: save } }, t('save'))
//   h('ul', null, items.map((it) => h('li', null, it.name)))

const SVG_NS = 'http://www.w3.org/2000/svg';

// Attributes that are set as DOM properties (their live state is the property).
const PROPS = new Set(['value', 'checked', 'selected', 'disabled', 'hidden', 'indeterminate', 'multiple', 'readOnly', 'required']);

/**
 * Creates an element.
 *
 * attrs keys:
 * - `class`: string, array (falsy entries skipped) or { name: boolean }
 * - `dataset`: { key: value } → data-key attributes
 * - `style`: { prop: value } applied through the CSSOM (setProperty); strings are
 *   rejected because the CSP forbids inline style attributes
 * - `on`: { event: handler } → addEventListener (no inline handlers exist)
 * - `ref`: function receiving the element
 * - value/checked/disabled/hidden/…: set as properties
 * - everything else: setAttribute (null/undefined/false skip; true → "")
 *
 * children: strings/numbers become text nodes; Nodes are appended; arrays are
 * flattened; null/undefined/false are skipped.
 *
 * @param {string} tag
 * @param {object|null} [attrs]
 * @param {...any} children
 * @returns {HTMLElement}
 */
export function h(tag, attrs, ...children) {
  const el = document.createElement(tag);
  applyAttrs(el, attrs);
  append(el, children);
  return el;
}

/** Like h() but in the SVG namespace (icons, overlays). */
export function svg(tag, attrs, ...children) {
  const el = document.createElementNS(SVG_NS, tag);
  applyAttrs(el, attrs);
  append(el, children);
  return el;
}

function applyAttrs(el, attrs) {
  if (!attrs) return;
  for (const [key, value] of Object.entries(attrs)) {
    if (value === undefined || value === null) continue;
    if (key === 'class') {
      const cls = classNames(value);
      if (cls) el.setAttribute('class', cls);
    } else if (key === 'dataset') {
      for (const [k, v] of Object.entries(value)) {
        if (v !== undefined && v !== null) el.dataset[k] = String(v);
      }
    } else if (key === 'style') {
      if (typeof value === 'string') {
        throw new TypeError('h(): style must be an object (CSP forbids inline style attributes)');
      }
      for (const [prop, v] of Object.entries(value)) {
        if (v === undefined || v === null) continue;
        el.style.setProperty(prop.startsWith('--') ? prop : kebab(prop), String(v));
      }
    } else if (key === 'on') {
      for (const [type, handler] of Object.entries(value)) {
        if (handler) el.addEventListener(type, handler);
      }
    } else if (key === 'ref') {
      value(el);
    } else if (key === 'text') {
      el.textContent = String(value);
    } else if (PROPS.has(key)) {
      el[key] = value;
    } else if (key.startsWith('on') && typeof value === 'function') {
      throw new TypeError(`h(): use on: { ${key.slice(2)}: fn } instead of ${key}`);
    } else if (value === false) {
      continue;
    } else {
      el.setAttribute(key, value === true ? '' : String(value));
    }
  }
}

function kebab(s) {
  return s.replace(/[A-Z]/g, (c) => '-' + c.toLowerCase());
}

/** Joins class names from strings, arrays and { name: bool } objects. */
export function classNames(value) {
  if (!value) return '';
  if (typeof value === 'string') return value;
  if (Array.isArray(value)) return value.map(classNames).filter(Boolean).join(' ');
  return Object.entries(value).filter(([, on]) => on).map(([name]) => name).join(' ');
}

/** Appends children (see h()) to a node; returns the node. */
export function append(parent, ...children) {
  for (const child of children.flat(Infinity)) {
    if (child === null || child === undefined || child === false || child === true) continue;
    parent.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return parent;
}

/** Removes all children of a node; returns the node. */
export function clear(node) {
  node.replaceChildren();
  return node;
}

/** Replaces all children of a node with the given ones. */
export function replace(node, ...children) {
  clear(node);
  return append(node, ...children);
}

/** A document fragment of the given children. */
export function frag(...children) {
  return append(document.createDocumentFragment(), ...children);
}

/** querySelector with an optional root. */
export function qs(selector, root = document) {
  return root.querySelector(selector);
}

/** querySelectorAll as an array. */
export function qsa(selector, root = document) {
  return Array.from(root.querySelectorAll(selector));
}

/**
 * Clones `<template id="…">` from index.html. Returns { root, slots } where
 * `root` is a DocumentFragment and `slots` maps every data-slot name to its element.
 */
export function fromTemplate(id) {
  const tpl = document.getElementById(id);
  if (!(tpl instanceof HTMLTemplateElement)) throw new Error(`no template #${id}`);
  const root = tpl.content.cloneNode(true);
  const slots = {};
  for (const el of root.querySelectorAll('[data-slot]')) slots[el.dataset.slot] = el;
  return { root, slots };
}

let idCounter = 0;
/** A document-unique id with a readable prefix (for label/aria wiring). */
export function uid(prefix = 'id') {
  idCounter += 1;
  return `${prefix}-${idCounter}`;
}

/** Announces a message to screen readers through the polite live region. */
export function announce(message) {
  const region = document.getElementById('announcer');
  if (!region) return;
  region.textContent = '';
  // A separate task so repeated identical messages are announced again.
  setTimeout(() => { region.textContent = message; }, 30);
}

/** Moves focus to an element without scrolling the page when possible. */
export function focus(el) {
  if (!el) return;
  try {
    el.focus({ preventScroll: true });
  } catch {
    el.focus();
  }
}

/** Downloads text or a Blob as a file (via a blob: URL; no data: URLs under the CSP). */
export function downloadFile(name, content, type = 'text/plain;charset=utf-8') {
  const blob = content instanceof Blob ? content : new Blob([content], { type });
  const url = URL.createObjectURL(blob);
  const a = h('a', { href: url, download: name, hidden: true });
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 10_000);
}

/** Copies text to the clipboard; resolves to true on success. */
export async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}
