// Extra line icons of the media package (same 24×24 stroke style as core/icons.js;
// names not defined here fall back to the core set).

import { svg } from '../core/dom.js';
import { icon as coreIcon, ICON_NAMES } from '../core/icons.js';

const ICONS = {
  star: ['M12 3.5l2.6 5.3 5.9.9-4.3 4.1 1 5.8-5.2-2.7-5.2 2.7 1-5.8-4.3-4.1 5.9-.9z'],
  reject: ['M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18z', 'M8.5 8.5l7 7', 'M15.5 8.5l-7 7'],
  play: ['M7 4.5v15l12-7.5z'],
  pause: ['M8 5v14', 'M16 5v14'],
  zoomIn: ['M10.5 17a6.5 6.5 0 1 0 0-13 6.5 6.5 0 0 0 0 13z', 'M15.5 15.5L20 20', 'M10.5 8v5', 'M8 10.5h5'],
  zoomOut: ['M10.5 17a6.5 6.5 0 1 0 0-13 6.5 6.5 0 0 0 0 13z', 'M15.5 15.5L20 20', 'M8 10.5h5'],
  fullscreen: ['M4 9V4h5', 'M20 9V4h-5', 'M4 15v5h5', 'M20 15v5h-5'],
  slideshow: ['M3 5h18v12H3z', 'M10 8.5v5l4-2.5z', 'M8 21h8'],
  eye: ['M2.5 12S6 5.5 12 5.5 21.5 12 21.5 12 18 18.5 12 18.5 2.5 12 2.5 12z', 'M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6z'],
  eyeOff: ['M3 3l18 18', 'M10.6 5.6A9.8 9.8 0 0 1 12 5.5c6 0 9.5 6.5 9.5 6.5a17 17 0 0 1-3 3.8', 'M6.6 6.6A16.6 16.6 0 0 0 2.5 12S6 18.5 12 18.5a9.5 9.5 0 0 0 4.4-1.1', 'M9.9 9.9a3 3 0 0 0 4.2 4.2'],
  restore: ['M4 12a8 8 0 1 0 2.3-5.7', 'M4 5v5h5'],
  clock: ['M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18z', 'M12 7v5l3 2'],
  video: ['M3 6h12v12H3z', 'M15 10l6-3v10l-6-3'],
  live: ['M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6z', 'M12 18.5a6.5 6.5 0 1 0 0-13 6.5 6.5 0 0 0 0 13z', 'M12 21.5a9.5 9.5 0 1 0 0-19 9.5 9.5 0 0 0 0 19z'],
  image: ['M4 5h16v14H4z', 'M4 16l5-5 4 4 3-3 4 4', 'M15.5 8.5h.01'],
  checkCircle: ['M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18z', 'M8 12.5l3 3 5-6'],
  sort: ['M7 4v16', 'M3.5 16.5L7 20l3.5-3.5', 'M17 20V4', 'M13.5 7.5L17 4l3.5 3.5'],
  file: ['M6 3h8l4 4v14H6z', 'M14 3v4h4'],
  calendar: ['M4 6h16v14H4z', 'M4 10h16', 'M8 3v4', 'M16 3v4'],
  flipH: ['M12 3v18', 'M9 7L4 17h5z', 'M15 7l5 10h-5z'],
  flipV: ['M3 12h18', 'M7 9l10-5v5z', 'M7 15l10 5v-5z'],
  removeLib: ['M4 5h16v14H4z', 'M9 12h6'],
  enhance: ['M4 20L15 9', 'M13 7l4 4', 'M18 3v4', 'M16 5h4', 'M20 11v2', 'M19 12h2', 'M9 3v2', 'M8 4h2'],
  paste: ['M8 4h8v3H8z', 'M6 5H5v16h14V5h-1', 'M9 12h6', 'M9 16h4'],
  offline: ['M3 3l18 18', 'M8.5 8.5A5 5 0 0 0 6 17h11', 'M11 6.2A6 6 0 0 1 18 11a4 4 0 0 1 2.6 5.3'],
};

/** An icon from the media set or the core set. */
export function mediaIcon(name, opts = {}) {
  const paths = ICONS[name];
  if (!paths) return coreIcon(ICON_NAMES.includes(name) ? name : 'info', opts);
  const attrs = {
    class: ['icon', opts.class],
    viewBox: '0 0 24 24',
    width: '24',
    height: '24',
    fill: opts.filled ? 'currentColor' : 'none',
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
