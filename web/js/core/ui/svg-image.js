// Shows an SVG document received from the server (QR codes) without parsing it
// into the page: the text becomes a Blob behind a blob: URL shown by an <img>.
// An SVG in <img> cannot run script or load anything, and the CSP allows
// `img-src 'self' blob:`. The object URL is revoked on destroy().
//
//   const qr = svgImage(pairing.qr_svg, { alt: t('settings.devices.qrAlt'), class: 'qr' });
//   ctx.scope.own(qr); container.append(qr.el);

import { h } from '../dom.js';

export function svgImage(svgText, { alt = '', class: cls } = {}) {
  const url = URL.createObjectURL(new Blob([svgText], { type: 'image/svg+xml' }));
  const el = h('img', { src: url, alt, class: cls, decoding: 'async' });
  return {
    el,
    destroy() {
      URL.revokeObjectURL(url);
    },
  };
}
