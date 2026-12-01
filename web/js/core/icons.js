// Line icons drawn with SVG DOM (no external sprite, no markup strings).
//
//   icon('trash')                      → <svg class="icon" aria-hidden="true">…</svg>
//   icon('trash', { label: t('x') })   → role="img" with an accessible name
//
// Each icon is a list of path data strings on a 24×24 grid, stroked with
// currentColor. Add new icons to ICONS (keep them simple and stroke-based).

import { svg } from './dom.js';

const ICONS = {
  logo: ['M4 6a2 2 0 0 1 2-2h12a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2z', 'M4 16l5-5 4 4 3-3 4 4', 'M15.5 8.5h.01'],
  menu: ['M4 6h16', 'M4 12h16', 'M4 18h16'],
  close: ['M6 6l12 12', 'M18 6L6 18'],
  timeline: ['M4 4h7v7H4z', 'M13 4h7v7h-7z', 'M4 13h7v7H4z', 'M13 13h7v7h-7z'],
  events: ['M4 6h16v14H4z', 'M4 10h16', 'M8 3v4', 'M16 3v4'],
  tags: ['M3 12V4h8l9 9-8 8z', 'M7.5 7.5h.01'],
  people: ['M9 11a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7z', 'M2.5 20a6.5 6.5 0 0 1 13 0', 'M16 4.5a3.5 3.5 0 0 1 0 6.5', 'M18 14a6.5 6.5 0 0 1 3.5 6'],
  map: ['M12 21s-6.5-6-6.5-11a6.5 6.5 0 0 1 13 0c0 5-6.5 11-6.5 11z', 'M12 12.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5z'],
  search: ['M10.5 17a6.5 6.5 0 1 0 0-13 6.5 6.5 0 0 0 0 13z', 'M15.5 15.5L20 20'],
  flag: ['M5 21V4', 'M5 4h11l-2 4 2 4H5'],
  import: ['M12 3v11', 'M7.5 9.5L12 14l4.5-4.5', 'M4 15v5h16v-5'],
  duplicates: ['M8 8h12v12H8z', 'M4 16V4h12'],
  folder: ['M3 6h6l2 2h10v11H3z'],
  missing: ['M6 3h8l4 4v14H6z', 'M14 3v4h4', 'M9.5 12l5 5', 'M14.5 12l-5 5'],
  trash: ['M4 7h16', 'M9 7V4h6v3', 'M6 7l1 13h10l1-13', 'M10 11v6', 'M14 11v6'],
  upload: ['M12 16V4', 'M7.5 8.5L12 4l4.5 4.5', 'M4 16v4h16v-4'],
  settings: ['M4 7h10', 'M18 7h2', 'M16 9a2 2 0 1 0 0-4 2 2 0 0 0 0 4z', 'M4 17h4', 'M12 17h8', 'M10 19a2 2 0 1 0 0-4 2 2 0 0 0 0 4z'],
  admin: ['M12 3l8 3v6c0 4.5-3.4 8-8 9-4.6-1-8-4.5-8-9V6z', 'M9 12l2 2 4-4'],
  user: ['M12 12a4 4 0 1 0 0-8 4 4 0 0 0 0 8z', 'M4 21a8 8 0 0 1 16 0'],
  logout: ['M15 4h4v16h-4', 'M10 8l-4 4 4 4', 'M6 12h11'],
  key: ['M8 15a4 4 0 1 0 0-8 4 4 0 0 0 0 8z', 'M11.5 12.5L20 12.5', 'M17 12.5v3', 'M20 12.5v2'],
  phone: ['M7 3h10v18H7z', 'M11 18h2'],
  plus: ['M12 5v14', 'M5 12h14'],
  more: ['M5 12h.01', 'M12 12h.01', 'M19 12h.01'],
  check: ['M5 12.5l4.5 4.5L19 7'],
  copy: ['M9 9h11v11H9z', 'M5 15H4V4h11v1'],
  download: ['M12 4v12', 'M7.5 11.5L12 16l4.5-4.5', 'M4 20h16'],
  refresh: ['M20 11a8 8 0 1 0-2.3 5.7', 'M20 5v6h-6'],
  help: ['M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18z', 'M9.5 9.5a2.5 2.5 0 1 1 3.5 2.3c-.6.3-1 .9-1 1.6v.6', 'M12 17h.01'],
  sun: ['M12 16a4 4 0 1 0 0-8 4 4 0 0 0 0 8z', 'M12 2v2', 'M12 20v2', 'M4.9 4.9l1.4 1.4', 'M17.7 17.7l1.4 1.4', 'M2 12h2', 'M20 12h2', 'M4.9 19.1l1.4-1.4', 'M17.7 6.3l1.4-1.4'],
  moon: ['M20 14.5A8 8 0 0 1 9.5 4a8 8 0 1 0 10.5 10.5z'],
  shield: ['M12 3l8 3v6c0 4.5-3.4 8-8 9-4.6-1-8-4.5-8-9V6z'],
  info: ['M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18z', 'M12 11v6', 'M12 7.5h.01'],
  warning: ['M12 3l10 18H2z', 'M12 10v5', 'M12 18h.01'],
  edit: ['M4 20h4L19 9l-4-4L4 16z', 'M13.5 6.5l4 4'],
  chevronDown: ['M6 9l6 6 6-6'],
  chevronRight: ['M9 6l6 6-6 6'],
  chevronLeft: ['M15 6l-6 6 6 6'],
};

/** Names of all icons. */
export const ICON_NAMES = Object.keys(ICONS);

/**
 * Builds an icon element.
 * @param {string} name
 * @param {{ label?: string, class?: string }} [opts]
 */
export function icon(name, opts = {}) {
  const paths = ICONS[name] ?? ICONS.info;
  const attrs = {
    class: ['icon', opts.class],
    viewBox: '0 0 24 24',
    width: '24',
    height: '24',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.8',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    focusable: 'false',
  };
  if (opts.label) {
    attrs.role = 'img';
    attrs['aria-label'] = opts.label;
  } else {
    attrs['aria-hidden'] = 'true';
  }
  return svg('svg', attrs, paths.map((d) => svg('path', { d })));
}
