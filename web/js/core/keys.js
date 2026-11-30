// Keyboard-shortcut registry.
//
//   const off = shortcut('ctrl+a', selectAll, { description: 'shortcuts.selectAll', group: 'shortcuts.group.timeline' });
//   ctx.scope.add(off);   // views register through their scope so leaving the view unregisters
//
// Combos: modifiers `ctrl`, `alt`, `shift`, `meta`, `mod` (Ctrl, or ⌘ on macOS)
// joined with "+" to a key: a letter, digit, or a KeyboardEvent.key name
// ("Escape", "Delete", "ArrowLeft", "PageDown", "F2", "?", "+", "[", …). Keys are
// matched case-insensitively on event.key; for printable symbols shift is implied
// (write "?" not "shift+/"). Follow Shotwell's bindings where it has them.
//
// The most recently registered binding of a combo wins. Shortcuts do not fire while
// typing in an input/textarea/select/contenteditable unless `allowInInput: true`,
// nor while a modal dialog is open unless `inDialog: true`. `listShortcuts()` feeds
// the "?" help dialog; `description` and `group` are i18n keys.

const IS_MAC = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
const bindings = [];

function normalizeKey(key) {
  const k = key.length === 1 ? key.toLowerCase() : key;
  if (k === 'Esc') return 'Escape';
  if (k === 'Del') return 'Delete';
  if (k === 'space' || k === 'Space') return ' ';
  return k;
}

function parse(combo) {
  const parts = combo.split('+');
  // "ctrl++" → modifiers ["ctrl"], key "+".
  let key = parts.pop();
  if (key === '' && parts.length && parts[parts.length - 1] === '') {
    parts.pop();
    key = '+';
  }
  const mods = { ctrl: false, alt: false, shift: false, meta: false };
  for (const p of parts) {
    const m = p.toLowerCase();
    if (m === 'mod') mods[IS_MAC ? 'meta' : 'ctrl'] = true;
    else if (m in mods) mods[m] = true;
    else throw new Error(`keys: unknown modifier ${p} in ${combo}`);
  }
  return { key: normalizeKey(key), mods };
}

function printable(key) {
  return key.length === 1 && !/[a-z0-9]/.test(key);
}

function matches(b, e) {
  if (normalizeKey(e.key) !== b.key) return false;
  if (e.ctrlKey !== b.mods.ctrl || e.altKey !== b.mods.alt || e.metaKey !== b.mods.meta) return false;
  // Shift is part of producing symbols like "?" — ignore it for printable symbols.
  if (!printable(b.key) && e.shiftKey !== b.mods.shift) return false;
  return true;
}

function isTyping(target) {
  if (!(target instanceof Element)) return false;
  if (target.isContentEditable) return true;
  if (target instanceof HTMLTextAreaElement || target instanceof HTMLSelectElement) return true;
  if (target instanceof HTMLInputElement) {
    return !['checkbox', 'radio', 'button', 'submit', 'reset', 'range', 'color', 'file'].includes(target.type);
  }
  return false;
}

/**
 * Registers a shortcut; returns the unregister function.
 * @param {string} combo
 * @param {(e: KeyboardEvent) => void|boolean} handler  return false to let the event continue
 * @param {object} [opts] { description, group, allowInInput, inDialog, hidden }
 */
export function shortcut(combo, handler, opts = {}) {
  const b = { combo, handler, ...parse(combo), ...opts };
  bindings.push(b);
  return () => {
    const i = bindings.indexOf(b);
    if (i >= 0) bindings.splice(i, 1);
  };
}

/** Registered shortcuts that have a description (for the help dialog). */
export function listShortcuts() {
  const seen = new Set();
  const out = [];
  for (let i = bindings.length - 1; i >= 0; i--) {
    const b = bindings[i];
    if (!b.description || b.hidden || seen.has(b.combo)) continue;
    seen.add(b.combo);
    out.push({ combo: b.combo, description: b.description, group: b.group ?? 'shortcuts.group.general' });
  }
  return out.reverse();
}

/** Human-readable form of a combo ("Ctrl+Z", "⌘Z"). */
export function formatCombo(combo) {
  const { key, mods } = parse(combo);
  const names = [];
  if (mods.ctrl) names.push(IS_MAC ? '⌃' : 'Ctrl');
  if (mods.alt) names.push(IS_MAC ? '⌥' : 'Alt');
  if (mods.shift && !printable(key)) names.push(IS_MAC ? '⇧' : 'Shift');
  if (mods.meta) names.push(IS_MAC ? '⌘' : 'Meta');
  const keyName = key === ' ' ? 'Space' : key.length === 1 ? key.toUpperCase() : key;
  return IS_MAC ? names.join('') + keyName : [...names, keyName].join('+');
}

document.addEventListener('keydown', (e) => {
  // Autofill sends keydown events without a key.
  if (e.defaultPrevented || e.isComposing || typeof e.key !== 'string' || !e.key) return;
  const typing = isTyping(e.target);
  const dialogOpen = document.querySelector('dialog[open]') !== null;
  for (let i = bindings.length - 1; i >= 0; i--) {
    const b = bindings[i];
    if (!matches(b, e)) continue;
    if (typing && !b.allowInInput) continue;
    if (dialogOpen && !b.inDialog) continue;
    if (b.handler(e) !== false) {
      e.preventDefault();
      return;
    }
  }
});
