// Extra stroke icons of package 8d (editor, people, map), drawn like js/core/icons.js
// (SVG DOM, 24×24 grid, currentColor). Falls back to the core set for other names.

import { svg } from '../../core/dom.js';
import { icon as coreIcon, ICON_NAMES } from '../../core/icons.js';

const ICONS = {
  rotateLeft: ['M4 4v5h5', 'M4.6 9A8 8 0 1 1 6 16.5'],
  rotateRight: ['M20 4v5h-5', 'M19.4 9A8 8 0 1 0 18 16.5'],
  flipH: ['M12 3v18', 'M9 7L4 17h5z', 'M15 7l5 10h-5z'],
  flipV: ['M3 12h18', 'M7 9L17 4v5z', 'M7 15l10 5v-5z'],
  crop: ['M6 2v16h16', 'M2 6h16v16'],
  straighten: ['M3 17L21 7', 'M3 20h18', 'M7 20a5 5 0 0 0-1-3'],
  redeye: ['M2 12s4-7 10-7 10 7 10 7-4 7-10 7S2 12 2 12z', 'M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6z'],
  adjust: ['M12 21a9 9 0 1 0 0-18z', 'M12 3a9 9 0 0 1 0 18'],
  enhance: ['M5 19L15 9', 'M14 4l1 2 2 1-2 1-1 2-1-2-2-1 2-1z', 'M19 11l.7 1.3L21 13l-1.3.7L19 15l-.7-1.3L17 13l1.3-.7z'],
  undo: ['M9 14L4 9l5-5', 'M4 9h10a6 6 0 0 1 0 12h-3'],
  redo: ['M15 14l5-5-5-5', 'M20 9H10a6 6 0 0 0 0 12h3'],
  revert: ['M3 12a9 9 0 1 0 3-6.7', 'M3 4v5h5'],
  swap: ['M7 4v16', 'M4 7l3-3 3 3', 'M17 20V4', 'M14 17l3 3 3-3'],
  pin: ['M12 21s-6.5-6-6.5-11a6.5 6.5 0 0 1 13 0c0 5-6.5 11-6.5 11z', 'M12 12.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5z'],
  pinOff: ['M12 21s-6.5-6-6.5-11a6.5 6.5 0 0 1 13 0c0 5-6.5 11-6.5 11z', 'M4 4l16 16'],
  faceAdd: ['M4 8V4h4', 'M16 4h4v4', 'M20 16v4h-4', 'M8 20H4v-4', 'M12 9v6', 'M9 12h6'],
  merge: ['M6 4v5a6 6 0 0 0 6 6h0a6 6 0 0 0 6-6V4', 'M12 15v5'],
  split: ['M12 4v5', 'M12 9L6 20', 'M12 9l6 11'],
  hide: ['M3 3l18 18', 'M10.6 5.1A9.8 9.8 0 0 1 12 5c6 0 10 7 10 7a17 17 0 0 1-3 3.7', 'M6.6 6.6C3.9 8.3 2 12 2 12s4 7 10 7a9.5 9.5 0 0 0 5.4-1.6'],
  show: ['M2 12s4-7 10-7 10 7 10 7-4 7-10 7S2 12 2 12z', 'M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6z'],
  image: ['M4 5h16v14H4z', 'M4 16l5-5 4 4 3-3 4 4', 'M15.5 8.5h.01'],
  grid: ['M4 4h7v7H4z', 'M13 4h7v7h-7z', 'M4 13h7v7H4z', 'M13 13h7v7h-7z'],
  calendar: ['M4 6h16v14H4z', 'M4 10h16', 'M8 3v4', 'M16 3v4'],
  link: ['M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1', 'M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1'],
  layers: ['M12 3l9 5-9 5-9-5z', 'M3 13l9 5 9-5'],
};

/** An icon from the 8d set (or the core set). */
export function icon(name, opts = {}) {
  const paths = ICONS[name];
  if (!paths) return coreIcon(ICON_NAMES.includes(name) ? name : 'info', opts);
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
