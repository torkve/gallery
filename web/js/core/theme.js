// Light/dark theme. "auto" follows prefers-color-scheme (CSS handles it when
// <html> has no data-theme); "light"/"dark" set data-theme on <html>. All colours
// are custom properties in css/app.css.

const STORAGE_KEY = 'gallery.theme';
export const THEMES = ['auto', 'light', 'dark'];

/** The stored preference: "auto" | "light" | "dark". */
export function getTheme() {
  try {
    const v = localStorage.getItem(STORAGE_KEY);
    return THEMES.includes(v) ? v : 'auto';
  } catch {
    return 'auto';
  }
}

/** The theme actually shown: "light" | "dark". */
export function effectiveTheme() {
  const pref = getTheme();
  if (pref !== 'auto') return pref;
  return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

/** Applies the stored preference to the document. */
export function applyTheme() {
  const pref = getTheme();
  const root = document.documentElement;
  if (pref === 'auto') delete root.dataset.theme;
  else root.dataset.theme = pref;
  const meta = document.querySelector('meta[name="theme-color"]');
  if (meta) meta.setAttribute('content', effectiveTheme() === 'dark' ? '#171b21' : '#1f6feb');
}

/** Stores and applies a preference. */
export function setTheme(pref) {
  try {
    if (pref === 'auto') localStorage.removeItem(STORAGE_KEY);
    else if (THEMES.includes(pref)) localStorage.setItem(STORAGE_KEY, pref);
  } catch {
    // Private mode: applies to this page only.
  }
  applyTheme();
  if (pref !== 'auto' && THEMES.includes(pref)) document.documentElement.dataset.theme = pref;
}

window.matchMedia('(prefers-color-scheme: dark)').addEventListener('change', applyTheme);
