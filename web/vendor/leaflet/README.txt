Leaflet — vendored third-party code (the only one in web/, see web/README.md)
==========================================================================

Version:  1.9.4 (latest stable release; 2.0 is still in beta)
Source:   the official release archive
          https://github.com/Leaflet/Leaflet/releases/download/v1.9.4/leaflet.zip
          SHA-256 aaec1d5c3239a613a53e996087629aca1483cb2f0438b11b8a335c6cede4c16b
Licence:  BSD 2-Clause, LICENSE.txt (= LICENSE of the v1.9.4 tag,
          SHA-256 53e8dc25862014e4324741ca18fbe3611e11d42ef69f59f86ea8c5389647d4cb)

Files taken from dist/ of the archive (SHA-256 of the release files; all are
byte-identical except leaflet-src.esm.js, patched as described below):

  leaflet-src.esm.js     9298ef57aa4a7371cccd45885bcc33af0149f0650b85d385ab8fd7baba112efb (release)
                         e4120b6a4a110356c53d108f67209d60790f84b7cad34a8a3e5c629f9183577f (patched, shipped)
  leaflet.css            a7837102824184820dfa198d1ebcd109ff6d0ff9a2672a074b9a1b4d147d04c6
  images/layers.png      1dbbe9d028e292f36fcba8f8b3a28d5e8932754fc2215b9ac69e4cdecf5107c6
  images/layers-2x.png   066daca850d8ffbef007af00b06eac0015728dee279c51f3cb6c716df7c42edf
  images/marker-icon.png 574c3a5cca85f4114085b6841596d62f00d7c892c7b03f28cbfa301deb1dc437
  images/marker-icon-2x.png 00179c4c1ee830d3a108412ae0d294f55776cfeb085c60129a39aa6fc4ae2528
  images/marker-shadow.png  264f5c640339f042dd729062cfc04c17f8ea0f29882b538e3848ed8f10edb4da

The source maps (*.map) are not shipped; the trailing sourceMappingURL comment of
leaflet-src.esm.js is left in place (only developer tools fetch it; it answers 404).

Patch (one place, marked "gallery CSP patch" in the file): Leaflet cancels tile
loads by setting the <img> src to `emptyImageUrl`, a data: URL of a 1×1 GIF, which
the CSP (img-src 'self' blob:) blocks and reports. The patch makes `emptyImageUrl` a
blob: URL of the same 26-byte GIF (created once at module load). Nothing else is
changed; re-apply it after an update and re-check the hashes.

CSP (default-src 'self', no inline style): Leaflet positions elements through the
CSSOM (element.style), which the CSP allows, and loads tiles as <img> from the
same-origin proxy. Its markup-string code paths are avoided by the client
(web/js/views/map/leaflet.js): no attribution control (the client renders the
attribution itself with textContent), no layers control, no string popups,
tooltips or DivIcon html (DOM nodes only). The zoom control's "+"/"−" labels are
static strings without style attributes. tests/web/smoke_8d.py fails on any CSP
violation report while the map is used.

To update: download the new release archive, check its SHA-256 against the GitHub
release, copy the same files, update the hashes above, run the smoke tests.
