#!/usr/bin/env python3
"""Browser tests of package 8d (editor, people/faces, map/places) on top of the
harness in smoke.py (headless Firefox over Marionette + WebDriver BiDi).

Suites:
  mock  — web/ via tests/web/devserver.py in mock mode (?mock=1): every 8d view and
          interaction against web/mock/mock-8d.js, the geometry unit tests
          (tests/web/editor_geometry_test.js) and an end-to-end screen ↔ raw-pixel
          check of the editor for all 8 EXIF orientations
  real  — the real `gallery serve` (debug build, real authentication): photos are
          uploaded through the resumable upload API, edited with the editor (every
          saved document must pass the server's validation), and the people / map /
          places views are exercised against whatever the server implements (routes
          answering 501 are reported, not failed)

Any console error, CSP violation report or missing i18n key fails a step.

    python3 tests/web/smoke_8d.py --suite mock
    python3 tests/web/smoke_8d.py --suite real --gallery target/debug/gallery
    python3 tests/web/smoke_8d.py --port-base 47300 --work /tmp/gallery-8d

Ports: --port-base N uses N (dev server), N+1… (Firefox Marionette / remote
debugging, gallery serve) instead of random free ports; the Firefox profile lives
under --work (default: a new temp directory).
"""

import argparse
import base64
import contextlib
import hashlib
import io
import itertools
import json
import pathlib
import shutil
import sys
import tempfile
import threading
import time
import traceback

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
import devserver  # noqa: E402
import smoke  # noqa: E402
from smoke import Browser, Failure, GalleryServer, Suite, check  # noqa: E402

GEOMETRY_TESTS = (HERE / "editor_geometry_test.js").read_text()

# Raw magenta square of the mock photo (web/mock/photo-o*.svg: 600 × 400, ×10 → basis).
MAGENTA_RAW = (0, 0, 300, 300)

PAGE_HELPERS = r"""
const ed = () => $('.view-editor') && $('.view-editor').editor;
const findColour = (test) => {
  const c = $('.view-editor .editor-canvas');
  const ctx = c.getContext('2d');
  const d = ctx.getImageData(0, 0, c.width, c.height).data;
  let x0 = 1e9, y0 = 1e9, x1 = -1, y1 = -1, n = 0;
  for (let y = 0; y < c.height; y += 1) for (let x = 0; x < c.width; x += 1) {
    const i = (y * c.width + x) * 4;
    if (test(d[i], d[i + 1], d[i + 2])) { n++; if (x < x0) x0 = x; if (y < y0) y0 = y; if (x > x1) x1 = x; if (y > y1) y1 = y; }
  }
  if (!n) return null;
  const r = c.getBoundingClientRect();
  const k = c.width / r.width;
  return { x: r.left + (x0 + x1 + 1) / 2 / k, y: r.top + (y0 + y1 + 1) / 2 / k, w: (x1 - x0 + 1) / k, h: (y1 - y0 + 1) / k, n };
};
const magenta = () => findColour((r, g, b) => r > 200 && g < 70 && b > 200);
const pixelAt = (cx, cy) => {
  const c = $('.view-editor .editor-canvas');
  const r = c.getBoundingClientRect();
  const k = c.width / r.width;
  return Array.from(c.getContext('2d').getImageData(Math.floor((cx - r.left) * k), Math.floor((cy - r.top) * k), 1, 1).data);
};
const mockLog = async () => (await import('/mock/mock-8d.js')).log();
const rawToClient = async (x, y) => {
  const G = await import('/js/views/editor/geometry.js');
  const v = ed().stage.view;
  const [dx, dy] = G.apply(v.mode === 'full' ? v.pipeline.rawToFull : v.pipeline.rawToDisplay, x, y);
  const [sx, sy] = v.fromTarget(dx, dy);
  const r = $('.editor-stage').getBoundingClientRect();
  return { x: r.left + sx, y: r.top + sy };
};
"""


# ----------------------------------------------------------------------------- input helpers

def pointer(b, actions):
    b.bidi.send("input.performActions", {"context": b.ctx, "actions": [{
        "type": "pointer", "id": "mouse8d", "parameters": {"pointerType": "mouse"}, "actions": actions}]})
    b.bidi.send("input.releaseActions", {"context": b.ctx})


def click_at(b, x, y):
    pointer(b, [
        {"type": "pointerMove", "x": int(round(x)), "y": int(round(y)), "origin": "viewport"},
        {"type": "pointerDown", "button": 0},
        {"type": "pointerUp", "button": 0},
    ])


def ctrl_click(b, x, y):
    b.bidi.send("input.performActions", {"context": b.ctx, "actions": [
        {"type": "key", "id": "kbd8d", "actions": [{"type": "keyDown", "value": "\ue009"}, {"type": "pause"}, {"type": "pause"}, {"type": "pause"}, {"type": "keyUp", "value": "\ue009"}]},
        {"type": "pointer", "id": "mouse8d", "parameters": {"pointerType": "mouse"}, "actions": [
            {"type": "pause"},
            {"type": "pointerMove", "x": int(round(x)), "y": int(round(y)), "origin": "viewport"},
            {"type": "pointerDown", "button": 0},
            {"type": "pointerUp", "button": 0},
            {"type": "pause"}]},
    ]})
    b.bidi.send("input.releaseActions", {"context": b.ctx})


def drag(b, x0, y0, x1, y1, steps=8):
    acts = [{"type": "pointerMove", "x": int(round(x0)), "y": int(round(y0)), "origin": "viewport"}, {"type": "pointerDown", "button": 0}]
    for i in range(1, steps + 1):
        acts.append({"type": "pointerMove", "x": int(round(x0 + (x1 - x0) * i / steps)), "y": int(round(y0 + (y1 - y0) * i / steps)), "origin": "viewport", "duration": 20})
    acts.append({"type": "pointerUp", "button": 0})
    pointer(b, acts)


CTRL = "\ue009"
SHIFT = "\ue008"


def chord(b, *keys):
    acts = [{"type": "keyDown", "value": k} for k in keys] + [{"type": "keyUp", "value": k} for k in reversed(keys)]
    b.bidi.send("input.performActions", {"context": b.ctx, "actions": [{"type": "key", "id": "kbd8d", "actions": acts}]})


def js(b, body, timeout=60):
    return b.js(PAGE_HELPERS + body, timeout=timeout)


def wait(b, cond, timeout=15, what=None):
    return b.wait("(async () => { %s\n return (%s); })()" % (PAGE_HELPERS, cond), timeout=timeout, what=what or cond)


def editor_ready(b, timeout=20):
    wait(b, "ed() && ed().stage.view && ed().stage.view.dims", timeout, "editor rendered")


def saved(b, timeout=15):
    """Saves the edits with the Save button (edits are saved on request only) and
    waits until the server holds them."""
    if b.js("const e = $('.view-editor') && $('.view-editor').editor; return !!(e && e.dirty);"):
        b.click("$('[data-action=save]')")
    wait(b, "ed() && ed().saveState === 'saved' && !ed().dirty", timeout, "edits saved")


def puts_of(b, mid):
    return js(b, "return (await mockLog()).filter((e) => e.op === 'put_edits' && e.id === %d).length;" % mid)


# ----------------------------------------------------------------------------- mock suite

def mock_suite(s: Suite):
    b = s.b

    def boot():
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        nav = b.js("return $$('nav#nav a[data-nav]').map((a) => a.dataset.nav);")
        check("people" in nav and "map" in nav, f"nav {nav}")
        mods = sorted("/" + str(p.relative_to(ROOT / "web")) for p in (ROOT / "web" / "js" / "views").rglob("*.js")
                      if p.parts[-2] in ("editor", "people", "map"))
        res = b.js("const mods = %s; const bad = []; for (const m of mods) { try { await import(m); } catch (e) { bad.push(m + ': ' + e); } } return { n: mods.length, bad };" % json.dumps(mods))
        check(not res["bad"], f"module errors: {res['bad']}")
        am = b.js("const M = await import('/js/views/map/leaflet.js'); return [M.parseBbox('170,-10,-170,10'), M.parseBbox('10,0,20,5'), M.parseBbox('10,5,20,0')];")
        check(am == [[[-10, 170], [10, 190]], [[0, 10], [5, 20]], None], f"bbox parsing (antimeridian) {am}")
        return f"{res['n']} 8d modules import"

    def geometry_unit_tests():
        r = b.js(GEOMETRY_TESTS)
        check(not r["failures"], "; ".join(r["failures"][:10]))
        return f"{r['passed']} assertions"

    def editor_orientation(o):
        mid = 2000 + o
        b.goto(s.url(f"/edit/{mid}?from=%2F"))
        b.wait_route("/edit/:id")
        editor_ready(b)
        wait(b, "magenta()", what="magenta square drawn")
        m = js(b, "return magenta();")
        info = js(b, "const e = ed(); return { o: e.history.current.orientation, scale: e.stage.view.scale, source: e.source.kind, k: e.source.k };")
        check(info["o"] == o, f"document orientation {info['o']} != {o}")
        # The square is 300 raw px wide: on screen its size must be 300 × scale either way.
        exp = 300 * info["scale"]
        check(abs(m["w"] - exp) < 3 and abs(m["h"] - exp) < 3, f"magenta drawn {m['w']:.1f}×{m['h']:.1f}, expected {exp:.1f}")
        # Red-eye: click the square's centre → the stored circle is in the raw square.
        b.click("$('[data-action=redeye]')")
        wait(b, "$('.editor-overlay[data-tool=redeye]')")
        click_at(b, m["x"], m["y"])
        wait(b, "ed().tool && ed().tool.trial().redeye.length === 1", what="circle placed")
        b.click("$('[data-action=tool-apply]')")
        wait(b, "!ed().tool && ed().history.current.redeye.length === 1")
        c = js(b, "return ed().history.current.redeye[0];")
        tol = 2 / info["scale"]
        check(abs(c["x"] - 150) <= tol + 1 and abs(c["y"] - 150) <= tol + 1, f"red-eye at raw {c}, expected ≈(150,150) ±{tol:.0f}")
        # The red-eye preview made the square's red channel (g+b)/2: no magenta left.
        wait(b, "(async () => { const p = await rawToClient(%d + 0.5, %d + 0.5); const px = pixelAt(p.x, p.y); return px[0] < 160 && px[2] > 200; })()" % (c["x"], c["y"]), what="red-eye applied in the preview")
        # Crop: drag a new rectangle from the square's centre 120 px towards the image centre.
        b.click("$('[data-action=crop]')")
        wait(b, "$('.editor-overlay[data-tool=crop]') && ed().stage.view.mode === 'full'")
        # Shrink the crop to the middle so the drag below starts outside it (a new rectangle).
        b.js("const t = $('.view-editor').editor.tool; const r = t.rect; t.rect = { x: r.x + r.w * 0.4, y: r.y + r.h * 0.4, w: r.w * 0.2, h: r.h * 0.2 }; return true;")
        time.sleep(0.2)
        # (The red-eye circle may cover the whole square now: locate it by its raw centre,
        # whose mapping the red-eye click above verified.)
        m = js(b, "return await rawToClient(150, 150);")
        full_scale = js(b, "return ed().stage.view.scale;")
        rect = js(b, "const v = ed().stage.view; return v.rect;")
        stage = js(b, "const r = $('.editor-stage').getBoundingClientRect(); return { x: r.left, y: r.top };")
        cx = stage["x"] + rect["x"] + rect["w"] / 2
        cy = stage["y"] + rect["y"] + rect["h"] / 2
        dx = 120 if cx > m["x"] else -120
        dy = 120 if cy > m["y"] else -120
        drag(b, m["x"], m["y"], m["x"] + dx, m["y"] + dy)
        b.click("$('[data-action=tool-apply]')")
        wait(b, "!ed().tool && ed().history.current.crop")
        crop = js(b, "return ed().history.current.crop;")
        corners = [(crop["left"], crop["top"]), (crop["right"] + 1, crop["top"]), (crop["left"], crop["bottom"] + 1), (crop["right"] + 1, crop["bottom"] + 1)]
        best = min(abs(x - 150) + abs(y - 150) for x, y in corners)
        check(best <= 2 * (tol + 2), f"crop {crop}: no corner at the raw square's centre (150,150), off by {best:.0f}")
        side = 120 / full_scale
        tol = 2 / full_scale
        w = crop["right"] - crop["left"] + 1
        h = crop["bottom"] - crop["top"] + 1
        check(abs(w - side) <= 2 * tol + 2 and abs(h - side) <= 2 * tol + 2, f"crop size {w}×{h}, expected ≈{side:.0f}")
        saved(b)
        log = js(b, "const M = await import('/js/views/editor/model.js'); return (await mockLog()).filter((e) => e.op === 'put_edits' && e.id === %d).map((e) => ({ v: M.validateEdits(e.edits), e: e.edits }));" % mid)
        check(log and all(x["v"] is None for x in log), f"saved documents invalid: {log}")
        last = log[-1]["e"]
        check("orientation" not in last, f"orientation stored although unchanged: {last}")
        return f"o={o}: red-eye raw ({c['x']},{c['y']}), crop {crop['left']},{crop['top']}–{crop['right']},{crop['bottom']}, {len(log)} PUTs valid"

    def editor_ops():
        b.goto(s.url("/edit/2001"))
        b.wait_route("/edit/:id")
        editor_ready(b)
        n0 = puts_of(b, 2001)
        b.js("$('.view-editor').focus(); document.activeElement.blur(); return true;")
        chord(b, CTRL, "r")
        wait(b, "ed().history.current.orientation === 6", what="ctrl+r rotates right")
        chord(b, CTRL, SHIFT, "r")
        wait(b, "ed().history.current.orientation === 1", what="ctrl+shift+r rotates left")
        b.click("$('[data-action=flip-h]')")
        wait(b, "ed().history.current.orientation === 2")
        b.click("$('[data-action=flip-v]')")
        wait(b, "ed().history.current.orientation === 3")
        chord(b, CTRL, "z")
        wait(b, "ed().history.current.orientation === 2", what="ctrl+z undoes")
        chord(b, CTRL, SHIFT, "z")
        wait(b, "ed().history.current.orientation === 3", what="ctrl+shift+z redoes")
        # Unsaved: nothing was PUT; the server renders the unsaved state
        # (POST render-preview; the mock's first answer is 503 + Retry-After: 1).
        check(puts_of(b, 2001) == n0, "edits were saved before Save was pressed")
        check(b.js("return $('.view-editor').dataset.save;") == "dirty" and not b.js("return $('[data-action=save]').disabled;"), "Save button / dirty state")
        wait(b, "(async () => $('.view-editor').dataset.serverRender === 'shown' && ((await mockLog()).filter((e) => e.op === 'render_preview' && e.id === 2001).pop() || {}).edits?.orientation === 3)()", 20, "render-preview of the unsaved edits shown")
        rp = js(b, "return (await mockLog()).filter((e) => e.op === 'render_preview' && e.id === 2001);")
        check(len(rp) >= 2 and rp[-1]["edits"].get("orientation") == 3, f"render-preview requests {rp[-2:]}")
        src = b.js("return $('.editor-server').getAttribute('src');")
        check(src.startswith("blob:"), f"server render src {src}")
        saved(b)
        check(b.js("return $('[data-action=save]').disabled;"), "Save stays enabled after saving")
        rev = js(b, "return ed().rev;")
        put = js(b, "return (await mockLog()).filter((e) => e.op === 'put_edits' && e.id === 2001).pop();")
        check(put["edits"].get("orientation") == 3, f"saved {put}")
        st = js(b, "return [$('.view-editor').dataset.save, $('[data-testid=save-status]').textContent, $('.view-editor').dataset.serverRender];")
        return f"rev {rev}; {len(rp)} render-preview requests (503 retried); status {st}"

    def editor_straighten():
        b.goto(s.url("/edit/2003"))
        b.wait_route("/edit/:id")
        editor_ready(b)
        b.click("$('[data-action=straighten]')")
        wait(b, "$('.editor-overlay[data-tool=straighten]')")
        b.js("const r = $('input[name=angle]'); r.value = '7.5'; r.dispatchEvent(new Event('input', { bubbles: true })); return true;")
        wait(b, "ed().tool.trial().straighten !== 0")
        a1 = js(b, "return ed().tool.trial().straighten;")
        # o=3 is not mirrored: the slider shows the raw angle.
        check(abs(a1 - 7.5) < 1e-9, f"slider → straighten {a1}")
        # Draw a horizon tilted by atan(30/300) on screen: the angle changes by that much.
        v = js(b, "const r = $('.editor-stage').getBoundingClientRect(); const v = ed().stage.view; return { x: r.left + v.rect.x + v.rect.w / 2, y: r.top + v.rect.y + v.rect.h / 2 };")
        drag(b, v["x"] - 150, v["y"] - 15, v["x"] + 150, v["y"] + 15)
        wait(b, "Math.abs(ed().tool.trial().straighten - 7.5) > 1")
        a2 = js(b, "return ed().tool.trial().straighten;")
        import math
        expect = 7.5 - math.degrees(math.atan(30 / 300))
        check(abs(a2 - expect) < 0.6, f"horizon → {a2}, expected ≈{expect:.2f}")
        b.key("\ue007")  # Enter applies
        wait(b, "!ed().tool && ed().history.current.straighten !== 0")
        saved(b)
        e = js(b, "return ed().toEdits();")
        v2 = js(b, "const M = await import('/js/views/editor/model.js'); return M.validateEdits(ed().toEdits());")
        check(v2 is None and e.get("crop"), f"straightened document {e} invalid: {v2}")
        return f"angle {e['straighten_deg']}, inscribed crop {e['crop']}"

    def editor_adjust():
        b.goto(s.url("/edit/2001"))
        b.wait_route("/edit/:id")
        editor_ready(b)
        before = js(b, "const c = $('.editor-canvas'); const r = c.getContext('2d').getImageData(Math.floor(c.width / 2), Math.floor(c.height / 2), 1, 1).data; return Array.from(r);")
        b.js("const r = $('input[name=exposure]'); r.value = '8'; r.dispatchEvent(new Event('input', { bubbles: true })); return true;")
        wait(b, "(() => { const c = $('.editor-canvas'); const r = c.getContext('2d').getImageData(Math.floor(c.width / 2), Math.floor(c.height / 2), 1, 1).data; return r[0] !== %d || r[1] !== %d || r[2] !== %d; })()" % tuple(before[:3]), what="live colour preview")
        b.js("const r = $('input[name=exposure]'); r.dispatchEvent(new Event('change', { bubbles: true })); return true;")
        wait(b, "ed().history.current.adjustments.exposure === 8")
        hist = b.js("const c = $('.editor-histogram'); const d = c.getContext('2d').getImageData(0, 0, c.width, c.height).data; let n = 0; for (let i = 3; i < d.length; i += 4) if (d[i]) n++; return n;")
        check(hist > 100, f"histogram drew {hist} pixels")
        b.js("const r = $('input[name=white]'); r.value = '200'; r.dispatchEvent(new Event('input', { bubbles: true })); r.dispatchEvent(new Event('change', { bubbles: true })); return true;")
        wait(b, "ed().history.current.adjustments.expansion.white === 200")
        b.click("$('[data-action=enhance]')")
        wait(b, "ed().history.current.adjustments.shadows === 6", what="enhance applied")
        saved(b)
        e = js(b, "return ed().toEdits();")
        check(e["adjustments"]["expansion"] == {"black": 4, "white": 251}, f"enhance {e}")
        # Copy, revert, paste.
        chord(b, CTRL, SHIFT, "c")
        b.click("$('[data-action=revert]')")
        b.wait("topDialog()")
        b.click("topDialog().querySelector('button.primary')")
        wait(b, "JSON.stringify(ed().toEdits()) === '{\"version\":1}'", what="reverted")
        saved(b)
        chord(b, CTRL, SHIFT, "v")
        wait(b, "ed().history.current.adjustments.shadows === 6", what="pasted")
        saved(b)
        puts = js(b, "return (await mockLog()).filter((e) => e.op === 'put_edits' && e.id === 2001).map((e) => e.expected_rev);")
        check(puts == sorted(puts) and len(set(puts)) == len(puts), f"expected_rev sequence {puts}")
        return f"{len(puts)} saves with expected_rev {puts}"

    def bulk_enhance_paste():
        # Runs after editor_adjust, which copied the enhanced adjustments (Ctrl+Shift+C).
        G = "$('[data-testid=media-grid]')._grid"
        copied = js(b, "return JSON.parse(sessionStorage.getItem('gallery.editor.adjustments') ?? 'null');")
        check(copied and copied.get("shadows") == 6 and copied.get("expansion") == {"black": 4, "white": 251}, f"editor clipboard {copied}")
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        wait(b, f"$('[data-testid=media-grid]') && $('[data-testid=media-grid]').dataset.ready === 'true'", 20, "grid ready")
        lib = "(await import('/mock/library.js'))"
        ids = js(b, """const m = await import('/js/core/api.js');
          const photos = (await m.api.get('/media', { query: { kind: 'photo', limit: 2 } })).items.map((x) => x.id);
          const video = (await m.api.get('/media', { query: { kind: 'video', limit: 1 } })).items[0].id;
          return { photos, video };""")
        sel = ids["photos"] + [ids["video"]]
        revs = js(b, "const m = await import('/js/core/api.js'); return Promise.all(%s.map(async (id) => (await m.api.get('/media/' + id)).edits_rev));" % sel)
        b.js(f"{G}.selection.set({sel}); return true;")
        wait(b, "!$('[data-testid=bulk-bar]').hidden && $('[data-action=\"editor.enhance\"]') && $('[data-action=\"editor.paste\"]')", what="enhance + paste in the bulk bar")
        check(not b.js("return $('[data-action=\"editor.paste\"]').disabled;"), "paste disabled with adjustments copied")
        n0 = js(b, f"return {lib}.requestLog().length;")
        # Enhance: only queued; the video comes back in `skipped`.
        b.click("$('[data-action=\"editor.enhance\"]')")
        wait(b, "byText('.toast', 'Enhance queued for 2 photos — the results appear shortly · 1 item skipped (not a photo)')", what="enhance queued toast")
        sent = js(b, f"return {lib}.requestLog().slice({n0}).filter((e) => e.path === '/media/bulk').map((e) => e.body);")
        check(sent == [{"media": sel, "op": "enhance"}], f"enhance request {sent}")
        # The results arrive later through /changes and refresh the tiles.
        wait(b, "(await Promise.all(%s.map(async (id) => (await (await import('/js/core/api.js')).api.get('/media/' + id)).edits_rev))).every((r, i) => r > %s[i])" % (ids["photos"], revs[:2]), 15, "enhance jobs finished")
        b.js("const c = await import('/js/media/changes.js'); await c.pollChangesNow(); return true;")
        b.js(f"await {G}.loadSegment({G}.source.locate({ids['photos'][0]})?.segment ?? {G}.source.segments[0]); return true;")
        wait(b, f"{G}.source.item({ids['photos'][0]})?.edits_rev > {revs[0]}", 15, "tile refreshed from /changes")
        # Paste adjustments: the editor's copy, geometry untouched (set_adjustments).
        wait(b, f"{G}.selection.size === 3", what="selection kept")
        n1 = js(b, f"return {lib}.requestLog().length;")
        b.click("$('[data-action=\"editor.paste\"]')")
        wait(b, "byText('.toast', 'Colour adjustments pasted to 2 photos · 1 item skipped (not a photo)')", what="paste toast")
        sent = js(b, f"return {lib}.requestLog().slice({n1}).filter((e) => e.path === '/media/bulk').map((e) => e.body);")
        want = {"exposure": 0, "contrast": 0, "saturation": 0, "tint": 0, "temperature": 0, "shadows": 0, "highlights": 0, "expansion": {"black": 0, "white": 255}}
        want.update(copied)
        check(len(sent) == 1 and sent[0]["op"] == "set_adjustments" and sent[0]["media"] == sel and sent[0]["args"] == {"adjustments": want}, f"paste request {sent} vs {want}")
        # Nothing copied: Paste stays visible but disabled, and says why.
        b.js("sessionStorage.removeItem('gallery.editor.adjustments'); return true;")
        b.goto(s.url("/"))
        b.wait_route("/")
        wait(b, f"$('[data-testid=media-grid]') && $('[data-testid=media-grid]').dataset.ready === 'true'", 20, "grid ready")
        b.js(f"{G}.selection.set({ids['photos'][:1]}); return true;")
        wait(b, "!$('[data-testid=bulk-bar]').hidden && $('[data-action=\"editor.paste\"]')", what="bulk bar")
        st = b.js("const x = $('[data-action=\"editor.paste\"]'); return { disabled: x.disabled, title: x.title };")
        check(st == {"disabled": True, "title": "No copied colour adjustments: copy them in the editor first"}, f"paste without a copy {st}")
        n2 = js(b, f"return {lib}.requestLog().length;")
        b.js("$('[data-action=\"editor.paste\"]').click(); return true;")
        time.sleep(0.5)
        check(js(b, f"return {lib}.requestLog().length;") == n2, "a disabled paste sent a request")
        b.js(f"{G}.selection.clear(); return true;")
        return f"enhance {sel} (video skipped, tiles refreshed from /changes); paste {json.dumps(sent[0]['args']['adjustments'])}; disabled without a copy"

    def editor_guard():
        b.goto(s.url("/edit/2002?from=%2Fpeople"))
        b.wait_route("/edit/:id")
        editor_ready(b)
        b.click("$('[data-action=crop]')")
        wait(b, "$('.editor-overlay[data-tool=crop]')")
        js(b, "const t = ed().tool; const r = t.rect; t.rect = { x: r.x + r.w * 0.2, y: r.y + r.h * 0.2, w: r.w * 0.5, h: r.h * 0.5 }; return true;")
        wait(b, "ed().tool.dirty")
        b.click("$('[data-action=close]')")
        b.wait("byText('dialog[open] h2', 'Unapplied changes')", what="guard dialog")
        b.click("byText('dialog[open] button', 'Stay')")
        b.wait("!topDialog()")
        check(b.js("return location.pathname;") == "/edit/2002", "left the editor")
        b.click("$('nav#nav a[data-nav=map]')")
        b.wait("byText('dialog[open] h2', 'Unapplied changes')", what="guard on a nav link")
        b.click("byText('dialog[open] button', 'Apply and leave')")
        # The applied crop is an unsaved edit now: leaving asks about it.
        b.wait("byText('dialog[open] h2', 'Unsaved edits')", what="unsaved-edits dialog")
        b.click("byText('dialog[open] button', 'Save')")
        b.wait_route("/map")
        b.goto(s.url("/edit/2002?from=%2Fpeople"))
        editor_ready(b)
        crop = js(b, "return ed().history.current.crop;")
        check(crop, "the crop saved on leaving is missing")
        # Done saves the edits and closes.
        n0 = puts_of(b, 2002)
        b.click("$('[data-action=rotate-right]')")
        wait(b, "ed().dirty")
        b.click("$('[data-action=close]')")
        b.wait_route("/people")
        check(puts_of(b, 2002) == n0 + 1, "Done did not save")
        # Discard on leaving keeps the server's version.
        b.js("(await import('/js/core/router.js')).navigate('/edit/2002?from=%2Fpeople'); return true;")
        b.wait_route("/edit/:id")
        editor_ready(b)
        b.click("$('[data-action=flip-h]')")
        wait(b, "ed().dirty")
        b.key("\ue00c")  # Escape
        b.wait("byText('dialog[open] h2', 'Unsaved edits')", what="Escape asks")
        b.click("byText('dialog[open] button', 'Discard')")
        b.wait_route("/people")
        check(puts_of(b, 2002) == n0 + 1, "Discard saved anyway")
        # Browser Back cannot be asked about beforehand: a toast offers to save.
        b.js("(await import('/js/core/router.js')).navigate('/edit/2002?from=%2Fpeople'); return true;")
        b.wait_route("/edit/:id")
        editor_ready(b)
        b.click("$('[data-action=flip-v]')")
        wait(b, "ed().dirty")
        b.js("history.back(); return true;")
        b.wait_route("/people")
        b.wait("byText('.toast', 'were not saved')", what="save-after-leaving toast")
        b.click("byText('.toast', 'were not saved').querySelector('button')")
        wait(b, "(async () => (await mockLog()).filter((e) => e.op === 'put_edits' && e.id === 2002).length === %d)()" % (n0 + 2), what="the toast's Save PUT the edits")
        return f"tool guard, unsaved-edits prompt (save / discard), Done saves, Back → toast saves; crop {crop}"

    def editor_dialogs():
        b.goto(s.url("/edit/1201"))
        b.wait_route("/edit/:id")
        editor_ready(b)
        st = b.js("return { notice: !!$('.editor-notice'), crop: $('[data-action=crop]').disabled, rotate: $('[data-action=rotate-left]').disabled };")
        check(not st["notice"] and not st["crop"] and not st["rotate"], f"edited RAW: geometry tools must work from the unedited preview: {st}")
        q = js(b, "const M = await import('/js/views/editor/source.js'); return M.sourceQuery({ id: 1201, edits_rev: ed().rev });")
        check(q.get("edits") == "none", f"source query {q}")
        b.key("\ue034")  # F4
        b.wait("topDialog() && $('form[data-form=taken-at]')", what="date dialog")
        b.js("const f = $('form[data-form=taken-at]'); fill(f.local, '2023-01-02T03:04:05'); fill(f.offset, '180'); f.requestSubmit(); return true;")
        b.wait("!topDialog()")
        p = js(b, "return (await mockLog()).filter((e) => e.op === 'patch' && e.id === 1201).pop();")
        check(p and p["body"]["taken_at"] == {"local": "2023-01-02T03:04:05", "offset_min": 180}, f"patch {p}")
        b.click("$('[data-action=more]')")
        b.click("byText('.menu [role=menuitem]', 'RAW developer')")
        b.wait("$('form[data-form=developer]')")
        b.js("const f = $('form[data-form=developer]'); f.querySelector('input[value=embedded]').checked = true; f.requestSubmit(); return true;")
        wait(b, "(async () => { const p = (await mockLog()).filter((e) => e.op === 'patch' && e.id === 1201).pop(); return p && p.body.developer; })()", what="developer patch")
        b.wait_route("/edit/:id")
        p2 = js(b, "return (await mockLog()).filter((e) => e.op === 'patch' && e.id === 1201).pop();")
        check(p2["body"] == {"developer": "embedded"}, f"developer patch {p2}")
        editor_ready(b)
        b.click("$('[data-action=more]')")
        b.click("byText('.menu [role=menuitem]', 'Upload an edited version')")
        b.wait("$('form[data-form=version]')")
        b.js("const f = $('form[data-form=version]'); const dt = new DataTransfer(); dt.items.add(new File([new Uint8Array([255, 216, 255, 217])], 'DSC_4211_edit.jpg', { type: 'image/jpeg' })); f.file.files = dt.files; f.requestSubmit(); return true;")
        b.wait("byText('.toast', 'Edited version uploaded')", what="version uploaded")
        # "Show the uploaded version" (checked) → PATCH current_file; the editor restarts.
        wait(b, "(async () => { const p = (await mockLog()).filter((e) => e.op === 'patch' && e.id === 1201).pop(); return p && p.body.current_file === 2101; })()", what="current_file patch")
        b.wait_route("/edit/:id")
        editor_ready(b)
        b.click("$('[data-action=more]')")
        b.click("byText('.menu [role=menuitem]', 'Shown version')")
        b.wait("$('form[data-form=current-file]')", what="version switcher")
        n = b.js("return $$('form[data-form=current-file] input[type=radio]').length;")
        b.js("const f = $('form[data-form=current-file]'); f.querySelector('input[value=master]').checked = true; f.requestSubmit(); return true;")
        wait(b, "(async () => { const p = (await mockLog()).filter((e) => e.op === 'patch' && e.id === 1201).pop(); return p && 'current_file' in p.body && p.body.current_file === null; })()", what="switch back to the master")
        b.wait_route("/edit/:id")
        return f"date/time, developer, edited version (shown), version switcher ({n} versions) → master"

    def viewer_hooks():
        b.goto(s.url("/people/5?view=1201"))
        b.wait_route("/people/:id")
        b.wait("$('.faces-overlay')", timeout=20, what="face overlay in the viewer")
        boxes = b.js("return $$('.faces-overlay .face-box').map((x) => [x.dataset.state, norm(x.textContent)]);")
        check(any(st == "confirmed" and "Мария" in txt for st, txt in boxes), f"boxes {boxes}")
        check(any(st == "suggested" and "Иван?" in txt for st, txt in boxes), f"boxes {boxes}")
        # Boxes are laid out once the image size is known (the overlay may remount
        # when the detail arrives): click a box that is displayed now.
        b.wait("(() => { const x = $('.faces-overlay .face-box[data-state=suggested]'); return !!x && x.getBoundingClientRect().width > 0; })()", 15, "suggested box laid out")
        time.sleep(0.3)
        b.click("$('.faces-overlay .face-box[data-state=suggested]')")
        b.wait("byText('.menu [role=menuitem]', 'Confirm Иван')")
        b.click("byText('.menu [role=menuitem]', 'Confirm Иван')")
        b.wait("$('.faces-overlay .face-box[data-face-id=\"312\"]') && $('.faces-overlay .face-box[data-face-id=\"312\"]').dataset.state === 'confirmed'", what="confirmed in place")
        # Draw a manual face.
        b.js("$('[data-action=\"people.drawFace\"]').click(); return true;")
        b.wait("$('.faces-overlay.drawing')")
        r = b.js("const r = $('.faces-overlay').getBoundingClientRect(); const im = $('.faces-overlay .face-box'); const ir = im.parentElement.getBoundingClientRect(); return { x: r.left + r.width * 0.45, y: r.top + r.height * 0.6 };")
        drag(b, r["x"], r["y"], r["x"] + 60, r["y"] + 70)
        b.wait("topDialog() && $('form[data-form=pick-person]')", what="assign dialog after drawing")
        b.js("fill(topDialog().querySelector('input[name=person]'), 'Anna'); return true;")
        b.click("topDialog().querySelector('button.primary')")
        b.wait("!topDialog()")
        b.wait("$$('.faces-overlay .face-box').some((x) => norm(x.textContent) === 'Anna')", what="manual face named")
        # Info panel slots: people + mini-map (1201 is located).
        slots = b.js("return { people: !!$('[data-slot=people]'), map: !!$('[data-slot=map]') };")
        check(slots["people"], f"people slot missing ({slots}); is the info panel open?")
        if slots["map"]:
            b.wait("$('[data-slot=map] .minimap[data-ready]')", timeout=20, what="mini-map rendered")
        return f"{len(boxes)} boxes; slots {slots}"

    def people_list_and_merge():
        b.goto(s.url("/people"))
        b.wait_route("/people")
        names = b.js("return $$('.people-card .people-card-name').map((x) => norm(x.textContent));")
        check(names[:3] == ["Мария", "Иван", "Anna"], f"names {names}")
        b.js("fill($('input[name=q]'), 'ив'); return true;")
        b.wait("$$('.people-card').length === 1 && norm($('.people-card-name').textContent) === 'Иван'", what="search filters people")
        b.js("fill($('input[name=q]'), ''); return true;")
        b.wait("$$('.people-card').length === 3")
        b.click("$('.people-card[data-person-id=\"7\"] .people-card-check')")
        b.click("$('.people-card[data-person-id=\"6\"] .people-card-check')")
        b.click("$('[data-action=merge-people]')")
        b.wait("$('form[data-form=merge-people]')")
        b.js("$$('form[data-form=merge-people] input[type=radio]').find((r) => r.value === '6').checked = true; return true;")
        b.click("topDialog().querySelector('button.primary')")
        b.wait("byText('.toast', 'People merged')")
        b.wait("$$('.people-card').length === 2", what="merged person gone")
        return ", ".join(names)

    def person_detail():
        b.goto(s.url("/people/5"))
        b.wait_route("/people/:id")
        b.click("$('[data-action=rename-person]')")
        b.wait("topDialog() && topDialog().querySelector('input[name=value]')")
        b.js("fill(topDialog().querySelector('input[name=value]'), 'Мария Иванова'); topDialog().querySelector('form').requestSubmit(); return true;")
        b.wait("norm($('main h1').textContent) === 'Мария Иванова'", what="renamed")
        b.click("$('a[data-tab=links]')")
        b.wait("$('[data-testid=person-links] li')")
        links = b.js("return $$('[data-testid=person-links] li').map((x) => norm(x.textContent));")
        b.click("$('[data-testid=person-links] [data-action=remove-link]')")
        b.wait("topDialog()")
        b.click("topDialog().querySelector('button.primary')")
        b.wait("byText('.toast', 'Link removed') && $$('[data-testid=person-links] li').length === %d" % (len(links) - 1), what="link removed")
        b.click("$('a[data-tab=faces]')")
        b.wait("$$('[data-testid=person-faces] .face-tile').length >= 3", timeout=20, what="faces of the person")
        n = b.js("return $$('[data-testid=person-faces] .face-tile').length;")
        b.click("$$('[data-testid=person-faces] .face-check')[0]")
        b.click("$$('[data-testid=person-faces] .face-check')[1]")
        b.click("$('[data-action=split-new]')")
        b.wait("topDialog() && topDialog().querySelector('input[name=value]')")
        b.js("fill(topDialog().querySelector('input[name=value]'), 'Ольга'); topDialog().querySelector('form').requestSubmit(); return true;")
        b.wait("byText('.toast', '2 faces moved')", what="split")
        fl = js(b, "return (await mockLog()).filter((e) => e.op === 'person_faces' && e.id === 5).map((e) => e.state);")
        check(fl[:2] == ["confirmed", "manual"], f"faces tab requests {fl}")
        b.js("fill($('[data-testid=faces-state]'), 'manual'); return true;")
        b.wait("new URLSearchParams(location.search).get('fstate') === 'manual' && document.documentElement.dataset.routeState === 'ready' && $('[data-testid=faces-state]').value === 'manual'", what="faces tab re-rendered with the state filter")
        wait(b, "(async () => (await mockLog()).filter((e) => e.op === 'person_faces' && e.id === 5).pop().state === 'manual')()", what="GET /people/5/faces?state=manual")
        b.click("$('a[data-tab=suggestions]')")
        b.wait("$('[data-testid=suggestions]')")
        b.click("$('[data-action=rename-person]')")
        b.key("\ue00c")
        b.wait("!topDialog()")
        return f"{n} faces (GET /people/5/faces?state={fl[:2]}), links: {links}"

    def suggestions_review():
        b.goto(s.url("/people/suggestions"))
        b.wait_route("/people/suggestions")
        n0 = b.js("return $$('.sugg-card').length;")
        check(n0 >= 3, f"{n0} suggestions")
        b.js("$('.sugg-card').focus(); return true;")
        b.key("y")
        b.wait(f"$$('.sugg-card').length === {n0 - 1}", what="Y confirms")
        b.wait("document.activeElement && document.activeElement.classList.contains('sugg-card')", what="focus moves on")
        b.key("n")
        b.wait(f"$$('.sugg-card').length === {n0 - 2}", what="N rejects")
        b.click("$$('.sugg-check')[0]")
        b.click("$$('.sugg-check')[1]")
        b.click("$('[data-action=confirm-selected]')")
        b.wait(f"$$('.sugg-card').length === {n0 - 4}", what="batch confirm")
        log = js(b, "return (await mockLog()).filter((e) => e.op.startsWith('face:')).map((e) => e.op);")
        return f"{n0} → {n0 - 4}; {log}"

    def clusters_review():
        b.goto(s.url("/people/unknown"))
        b.wait_route("/people/unknown")
        sizes = b.js("return $$('.cluster-card strong').map((x) => norm(x.textContent));")
        check(len(sizes) == 3, f"clusters {sizes}")
        # All faces of a cluster (GET /faces/clusters/{id}/faces); a face opens its photo.
        b.click("$$('.cluster-card [data-action=cluster-all]')[0]")
        b.wait("$$('.cluster-card')[0].querySelectorAll('[data-testid=cluster-faces] .face-tile').length >= 12", what="all faces of the biggest cluster")
        mid = b.js("return Number($$('.cluster-card')[0].querySelector('[data-testid=cluster-faces] .face-tile').dataset.mediaId);")
        b.click("$$('.cluster-card')[0].querySelector('.face-open')")
        b.wait(f"new URLSearchParams(location.search).get('view') === '{mid}' && $('[data-testid=viewer]') && !$('[data-testid=viewer]').hidden", what="viewer over the clusters page")
        b.key("\ue00c")
        b.wait("!location.search.includes('view=') && $$('.cluster-card').length === 3", what="viewer closed, clusters intact")
        # Dismiss the last cluster (POST …/dismiss), then Undo (POST …/restore).
        last = b.js("return Number($$('.cluster-card').pop().dataset.clusterId);")
        b.click("$$('.cluster-card').pop().querySelector('[data-action=dismiss-cluster]')")
        b.wait(f"!$('.cluster-card[data-cluster-id=\"{last}\"]') && byText('.toast', 'Cluster dismissed')", what="dismissed")
        b.click("byText('.toast', 'Cluster dismissed').querySelector('button')")
        b.wait(f"$('.cluster-card[data-cluster-id=\"{last}\"]') && $$('.cluster-card').length === 3", what="Undo restored the cluster")
        ops = js(b, "return (await mockLog()).filter((e) => e.op.startsWith('cluster:')).map((e) => e.op + ' ' + e.id);")
        check(ops[-2:] == [f"cluster:dismiss {last}", f"cluster:restore {last}"], f"cluster ops {ops}")
        # Name the first cluster after an existing person through the typeahead.
        b.click("$$('[data-action=name-cluster]')[0]")
        b.wait("topDialog() && $('form[data-form=pick-person]')")
        b.js("const i = topDialog().querySelector('input[name=person]'); i.focus(); fill(i, 'Ив'); return true;")
        b.wait("$$('.person-picker-option').some((o) => norm(o.textContent) === 'Иван')", what="typeahead offers Иван")
        b.key("\ue015")  # ArrowDown (no-op on a single match) then Enter picks
        b.key("\ue007")
        b.wait("topDialog().querySelector('input[name=person]').value === 'Иван'")
        b.click("topDialog().querySelector('button.primary')")
        b.wait("byText('.toast', 'Named Иван')", what="cluster named")
        a = js(b, "return (await mockLog()).filter((e) => e.op === 'cluster:assign').pop();")
        check(a and a["body"] == {"person_id": 6}, f"whole cluster assigned in one call: {a}")
        # Merge the two remaining clusters into a new person.
        b.click("$$('.cluster-check')[0]")
        b.click("$$('.cluster-check')[1]")
        b.click("$('[data-action=merge-clusters]')")
        b.wait("topDialog() && $('form[data-form=pick-person]')")
        b.js("fill(topDialog().querySelector('input[name=person]'), 'Новый'); return true;")
        b.click("topDialog().querySelector('button.primary')")
        b.wait("byText('.toast', 'Named Новый')")
        b.wait("$$('.cluster-card').length === 0 && !$('.view-people-clusters p.muted').hidden", what="all clusters handled")
        b.goto(s.url("/people"))
        b.wait_route("/people")
        names = b.js("return $$('.people-card .people-card-name').map((x) => norm(x.textContent));")
        check("Новый" in names, f"people {names}")
        ops = js(b, "return (await mockLog()).filter((e) => e.op.startsWith('cluster:')).map((e) => e.op);")
        return f"clusters {sizes}; all faces + viewer; dismiss + undo; people now {names}; {ops}"

    def map_view():
        b.goto(s.url("/map"))
        b.wait_route("/map")
        b.wait("$('.view-map').dataset.ready === 'true' && /^\\d+$/.test($('.view-map').dataset.clusters)", timeout=20, what="clusters drawn")
        n = b.js("return $$('.map-cluster').length;")
        check(n >= 3, f"{n} cluster markers")
        url = b.js("return location.search;")
        check("bbox=" in url and "z=" in url, f"URL {url}")
        tiles = b.js("return $$('.leaflet-tile').length;")
        check(tiles > 0, "no tiles")
        # Zoom in on the largest cluster with a click: a re-query at a higher zoom.
        z0 = b.js("return Number(new URLSearchParams(location.search).get('z'));")
        big = b.js("const c = $$('.map-cluster').sort((a, b) => Number(b.dataset.count) - Number(a.dataset.count))[0]; return [Number(c.dataset.lat), Number(c.dataset.lon)];")
        b.click("$$('.map-cluster').sort((a, b) => Number(b.dataset.count) - Number(a.dataset.count))[0]")
        b.wait(f"Number(new URLSearchParams(location.search).get('z')) > {z0} && /^\\d+$/.test($('.view-map').dataset.clusters)", timeout=20, what="zoomed in")
        bb = [float(x) for x in b.js("return new URLSearchParams(location.search).get('bbox');").split(",")]
        check(bb[0] <= big[1] <= bb[2] and bb[1] <= big[0] <= bb[3], f"zoomed to {bb}, the clicked cluster {big} is not in view")
        # Rapid moves: stale requests are aborted (fewer requests than moves reach the mock).
        before = js(b, "return (await mockLog()).filter((e) => e.op === 'clusters').length;")
        for _ in range(4):
            b.js("const m = $('.leaflet-container'); m.dispatchEvent(new WheelEvent('wheel', { deltaY: 120, clientX: m.getBoundingClientRect().left + 200, clientY: m.getBoundingClientRect().top + 150, bubbles: true })); return true;")
            time.sleep(0.12)
        time.sleep(1.2)
        after = js(b, "return (await mockLog()).filter((e) => e.op === 'clusters').length;")
        check(1 <= after - before <= 3, f"{after - before} cluster requests for 4 quick moves")
        # Filters: the same names as the timeline; the clusters request carries them.
        b.js("fill($('select[name=rating_min]'), '4'); return true;")
        b.wait("new URLSearchParams(location.search).get('rating_min') === '4'", what="filter in the URL")
        b.wait("(async () => (await import('/mock/mock-8d.js')).log().filter((e) => e.op === 'clusters').pop().query.includes('rating_min=4'))()", what="filter sent")
        # Shareable: reloading the URL restores the position.
        share = b.js("return location.pathname + location.search;")
        center = b.js("return new URLSearchParams(location.search).get('bbox');")
        b.goto(s.url(share))
        b.wait_route("/map")
        b.wait("$('.view-map').dataset.ready === 'true'", timeout=20)
        b.wait("/^\\d+$/.test($('.view-map').dataset.clusters)", timeout=20)
        again = b.js("return [new URLSearchParams(location.search).get('bbox'), new URLSearchParams(location.search).get('rating_min')];")
        check(again[1] == "4", f"filter lost on reload: {again}")
        return f"{n} clusters, {tiles} tiles; z {z0}→zoomed; quick moves → {after - before} requests; bbox {center} → {again[0]}"

    def map_open_area():
        loc = b.js("const { api } = await import('/js/core/api.js'); return (await api.get('/media/4000')).location;")
        b.goto(s.url(f"/map?c={loc['lat']},{loc['lon']}&z=17"))
        b.wait_route("/map")
        b.wait("$('.view-map').dataset.ready === 'true' && /^\\d+$/.test($('.view-map').dataset.clusters) && $$('.map-cluster').length > 0", timeout=20, what="clusters at max zoom")
        b.click("$('.map-cluster')")
        b.wait_route("/map/media")
        q = b.js("return location.search;")
        check("bbox=" in q, f"area URL {q}")
        return q

    def places_browser():
        b.goto(s.url("/map/places"))
        b.wait_route("/map/places")
        countries = b.js("return $$('[data-testid=places] .place-name').map((x) => norm(x.textContent));")
        check(countries == ["Russia", "Portugal", "Georgia"], f"countries (by media count) {countries}")
        b.click("byText('[data-testid=places] a.place-name', 'Russia')")
        b.wait_route("/map/places/:id")
        regions = b.js("return $$('[data-testid=places] .place-name').map((x) => norm(x.textContent));")
        b.click("byText('[data-testid=places] a.place-name', 'St.-Petersburg')")
        b.wait("location.pathname === '/map/places/16' && document.documentElement.dataset.routeState === 'ready'")
        crumbs = b.js("return $$('.breadcrumbs li').map((x) => norm(x.textContent));")
        b.click("$('[data-testid=places] [data-action=place-photos]')")
        b.wait_route("/map/media")
        h1 = b.js("return norm($('main h1').textContent);")
        check(h1 == "Photos in Saint Petersburg", f"h1 {h1!r}")
        return f"{countries} → {regions} → {crumbs}"

    def location_dialog():
        b.goto(s.url("/map/media?bbox=30.2,59.8,30.5,60.1&view=4000"))
        b.wait_route("/map/media")
        b.wait("$('[data-slot=map]')", timeout=20, what="viewer mini-map slot (info panel)")
        b.click("$('[data-slot=map] [data-action=edit-location]')")
        b.wait("topDialog() && $('[data-testid=location-map][data-ready]')", timeout=20, what="location dialog map")
        b.js("const i = topDialog().querySelector('input[name=place]'); i.focus(); fill(i, 'Soch'); return true;")
        b.wait("$$('.location-result').length === 1", what="place search")
        q = js(b, "return (await mockLog()).filter((e) => e.op === 'places_search').pop();")
        check(q and q["q"] == "Soch", f"GET /places/search {q}")
        b.key("\ue007")
        b.wait("Math.abs(Number(topDialog().querySelector('input[name=lat]').value) - 43.5855) < 1e-6")
        b.click("byText('dialog[open] button.primary', 'Save')")
        b.wait("!topDialog()")
        p = js(b, "return (await mockLog()).filter((e) => e.op === 'patch' && e.id === 4000).pop();")
        check(p and abs(p["body"]["location"]["lat"] - 43.5855) < 1e-6, f"patch {p}")
        # Drop a pin by clicking the map, then clear.
        b.click("$('[data-slot=map] [data-action=edit-location]')")
        b.wait("topDialog() && $('[data-testid=location-map][data-ready]')", timeout=20)
        r = b.js("const r = $('[data-testid=location-map]').getBoundingClientRect(); return { x: r.left + r.width * 0.3, y: r.top + r.height * 0.4 };")
        click_at(b, r["x"], r["y"])
        b.wait("$('[data-testid=location-map] .map-pin')", what="pin dropped")
        lat = b.js("return Number(topDialog().querySelector('input[name=lat]').value);")
        b.click("byText('dialog[open] button', 'Clear location')")
        b.wait("!topDialog()")
        p2 = js(b, "return (await mockLog()).filter((e) => e.op === 'patch' && e.id === 4000).pop();")
        check(p2["body"] == {"location": None}, f"clear {p2}")
        return f"place search → Sochi; pin at lat {lat:.3f}; cleared"

    def bulk_location():
        b.goto(s.url("/map/media?bbox=30.2,59.8,30.5,60.1"))
        b.wait_route("/map/media")
        b.wait("$$('.media-tile[data-id]').length >= 2", timeout=20, what="grid tiles")
        ids = b.js("return $$('.media-tile[data-id]').slice(0, 2).map((x) => Number(x.dataset.id));")
        for i in range(2):
            r = b.js("const r = $$('.media-tile[data-id]')[%d].getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 };" % i)
            ctrl_click(b, r["x"], r["y"])
        b.wait("byText('button', 'Set location…') || $$('.menu [role=menuitem]').length", timeout=10, what="bulk bar with the location action")
        btn = b.js("return !!byText('button', 'Set location…');")
        if not btn:
            raise Failure("bulk bar has no 'Set location…' button")
        b.click("byText('button', 'Set location…')")
        b.wait("topDialog() && $('[data-testid=location-map][data-ready]')", timeout=20)
        b.js("fill(topDialog().querySelector('input[name=lat]'), '38.7'); fill(topDialog().querySelector('input[name=lon]'), '-9.14'); return true;")
        b.click("byText('dialog[open] button.primary', 'Save')")
        b.wait("!topDialog()")
        p = js(b, "return (await mockLog()).filter((e) => e.op === 'bulk:set_location').pop();")
        check(p and len(p["ids"]) == 2 and p["args"]["location"]["lat"] == 38.7, f"bulk {p}")
        return f"ids {ids}"

    def russian_and_phone():
        b.goto(s.url("/settings"))
        b.wait_route("/settings")
        b.js("fill($('select[name=lang]'), 'ru'); return true;")
        b.wait("document.documentElement.lang === 'ru'")
        out = []
        # Place search finds localities without media too, named in Russian.
        b.goto(s.url("/map/media?bbox=30.2,59.8,30.5,60.1&view=4000"))
        b.wait_route("/map/media")
        # (The en step cleared this item's location: the slot offers "set" now.)
        b.wait("$('[data-slot=map] [data-action=edit-location], [data-slot=map] [data-action=set-location]')", timeout=20, what="location button (ru)")
        b.click("$('[data-slot=map] [data-action=edit-location], [data-slot=map] [data-action=set-location]')")
        b.wait("topDialog() && $('[data-testid=location-map][data-ready]')", timeout=20, what="location dialog (ru)")
        b.js("const i = topDialog().querySelector('input[name=place]'); i.focus(); fill(i, 'Vyb'); return true;")
        b.wait("$$('.location-result').length === 1 && norm($('.location-result span').textContent) === 'Выборг'", what="Vyborg (no media) as «Выборг»")
        b.click("byText('dialog[open] button', 'Отмена')")
        b.wait("!topDialog()", what="dialog closed")
        out.append("place search: Выборг")
        b.viewport(390, 844)
        try:
            for path, pattern in [("/people", "/people"), ("/people/unknown", "/people/unknown"), ("/people/suggestions", "/people/suggestions"), ("/people/5", "/people/:id"), ("/map", "/map"), ("/map/places", "/map/places"), ("/edit/2004", "/edit/:id")]:
                b.goto(s.url(path))
                h1 = b.wait_route(pattern)
                if pattern == "/map":
                    b.wait("$('.view-map').dataset.ready === 'true'", timeout=20)
                if pattern == "/edit/:id":
                    editor_ready(b)
                over = b.js("return document.documentElement.scrollWidth <= window.innerWidth + 1;")
                check(over, f"{path}: horizontal overflow on a phone")
                out.append(h1)
        finally:
            try:
                b.viewport(1280, 900)
                b.goto(s.url("/settings"))
                b.wait_route("/settings")
                b.js("fill($('select[name=lang]'), 'auto'); return true;")
            except Failure as e:
                print(f"  (cleanup after the ru/phone step failed: {e})", flush=True)
        return ", ".join(out)

    def export_tickets_of_fixtures():
        # An export ticket of 8d fixture items (editor, people, map) redeems; one that
        # also names an id no mock serves is refused, as the server's `no media`.
        b.goto(s.url("/?mock=editor"))
        b.wait_route("/")
        redeemed = b.js("""
          const { api, apiUrl } = await import('/js/core/api.js');
          const out = {};
          for (const [k, ids] of [['fixtures', [1201, 2001, 3000, 4000]], ['with absent', [2001, 99999999]]]) {
            const t = await api.post('/export/tickets', { media: ids, options: { variant: 'original' } });
            out[k] = apiUrl(t.url.slice('/api/v1'.length));
          }
          return out;""")
        check(redeemed["fixtures"] == "/mock/placeholder.svg" and redeemed["with absent"] == "/mock/export-refused",
              f"ticket redemption: {redeemed}")
        # An item the upload mock imported (ids from 5001) exists too, and a people photo
        # keeps existing when its only face is deleted.
        b.js("""
          sessionStorage.setItem('gallery.mockUploads', JSON.stringify({
            nextId: 901, nextMedia: 5002, uploads: {}, log: [],
            known: { ['ab'.repeat(32)]: 5001 } }));
          return true;""")
        b.goto(s.url("/"))
        b.wait_route("/")
        more = b.js("""
          const { api, apiUrl } = await import('/js/core/api.js');
          await api.del('/faces/400');
          const out = {};
          for (const [k, ids] of [['uploaded', [5001]], ['photo without its face', [3000]], ['absent upload id', [5002]]]) {
            const t = await api.post('/export/tickets', { media: ids, options: { variant: 'original' } });
            out[k] = apiUrl(t.url.slice('/api/v1'.length));
          }
          return out;""")
        check(more["uploaded"] == more["photo without its face"] == "/mock/placeholder.svg"
              and more["absent upload id"] == "/mock/export-refused", f"ticket redemption: {more}")
        return f"{redeemed}; {more}"

    def viewer_role():
        b.goto(s.url("/?mock=viewer"))
        b.wait_route("/")
        b.goto(s.url("/edit/2001"))
        h1 = b.wait_route("/forbidden")
        b.goto(s.url("/people"))
        b.wait_route("/people")
        checks = b.js("return $$('.people-card-check').length;")
        check(checks == 0, "viewer can select people for merging")
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        return f"/edit → {h1!r}; no merge selection"

    s.step("boot + 8d modules import", boot)
    s.step("editor geometry unit tests (8 orientations)", geometry_unit_tests)
    for o in range(1, 9):
        s.step(f"editor screen ↔ raw mapping, EXIF orientation {o}", editor_orientation, o)
    s.step("editor rotate/flip/undo/redo + shortcuts", editor_ops)
    s.step("editor straighten (slider + horizon line)", editor_straighten)
    s.step("editor colour, levels, histogram, enhance, revert, copy/paste", editor_adjust)
    s.step("bulk bar: enhance (queued) + paste the editor's adjustments", bulk_enhance_paste)
    s.step("editor save model: unsaved-changes guard, Done, discard, Back → save toast", editor_guard)
    s.step("editor: edited RAW from the unedited preview, date/time, developer, versions", editor_dialogs)
    s.step("viewer: face boxes, confirm, draw a face; slots", viewer_hooks)
    s.step("people list, search, merge", people_list_and_merge)
    s.step("person detail: rename, links, faces split, suggestions tab", person_detail)
    s.step("suggestions review (keyboard + batch)", suggestions_review)
    s.step("unknown clusters: all faces, dismiss + undo, assign to a person, merge", clusters_review)
    s.step("map: clusters, tiles, zoom, abort, filters, shareable URL (no CSP reports)", map_view)
    s.step("map: cluster at max zoom opens the area grid", map_open_area)
    s.step("places browser country → region → city → photos", places_browser)
    s.step("location dialog: place search, pin, clear (viewer slot)", location_dialog)
    s.step("bulk bar: set location of a selection", bulk_location)
    s.step("ru strings + phone layout of the 8d views", russian_and_phone)
    s.step("export tickets of 8d fixture items redeem", export_tickets_of_fixtures)
    s.step("viewer role", viewer_role)


# ----------------------------------------------------------------------------- real server

def make_jpeg(orientation=1, gps=None, size=(1200, 800), seed=0):
    """A JPEG with the mock scene layout (magenta top-left 5%), EXIF orientation and GPS."""
    from PIL import Image, ImageDraw
    w, h = size
    im = Image.new("RGB", size, (127, 178, 229))
    d = ImageDraw.Draw(im)
    d.rectangle([0, int(h * 0.65), w, h], fill=(79, 138, 60))
    d.ellipse([int(w * 0.1), int(h * 0.1), int(w * 0.23), int(h * 0.3)], fill=(255, 216, 77))
    d.rectangle([int(w * 0.72), int(h * 0.48), int(w * 0.9), int(h * 0.7)], fill=(192, 57, 43))
    d.rectangle([0, 0, int(w * 0.05), int(w * 0.05)], fill=(255, 0, 255))
    d.rectangle([w - 40 - seed, h - 40, w - 20, h - 20], fill=(seed * 7 % 255, 0, 0))
    exif = Image.Exif()
    exif[0x0112] = orientation
    exif[0x8769] = {0x9003: "2024:05:17 12:30:00"}  # Exif IFD: DateTimeOriginal
    exif[0x010F] = "Smoke"
    exif[0x0110] = "8d"
    if gps:
        lat, lon = gps

        from PIL.TiffImagePlugin import IFDRational

        def dms(v):
            v = abs(v)
            deg = int(v)
            minutes = int((v - deg) * 60)
            sec = round(((v - deg) * 60 - minutes) * 60 * 100)
            return (IFDRational(deg), IFDRational(minutes), IFDRational(sec, 100))
        exif[0x8825] = {1: "N" if lat >= 0 else "S", 2: dms(lat), 3: "E" if lon >= 0 else "W", 4: dms(lon)}
    buf = io.BytesIO()
    im.save(buf, "JPEG", quality=90, exif=exif.tobytes())
    return buf.getvalue()


UPLOAD_JS = r"""
const bytes = Uint8Array.from(atob(%(b64)s), (c) => c.charCodeAt(0));
const hex = Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256', bytes)), (x) => x.toString(16).padStart(2, '0')).join('');
const H = { 'X-Requested-With': 'gallery', 'Content-Type': 'application/json' };
const chk = await fetch('/api/v1/uploads/check', { method: 'POST', headers: H, body: JSON.stringify({ items: [{ sha256: hex, size: bytes.length }] }) });
const cj = await chk.json();
if (!chk.ok) return { stage: 'check', status: chk.status, body: cj };
if (cj.items[0].status === 'known') return { media_id: cj.items[0].media_id, known: true };
const start = await fetch('/api/v1/uploads', { method: 'POST', headers: H, body: JSON.stringify({ sha256: hex, size: bytes.length, file_name: %(name)s, mtime: '2024-05-17T09:31:00Z', client_meta: {} }) });
const sj = await start.json();
if (!start.ok) return { stage: 'start', status: start.status, body: sj };
if (sj.media_id && !start.headers.get('Upload-Token')) return { media_id: sj.media_id, known: true };
const token = start.headers.get('Upload-Token');
const patch = await fetch(`/api/v1/uploads/${sj.id}`, { method: 'PATCH', headers: { 'Upload-Token': token, 'Upload-Offset': '0', 'Content-Type': 'application/offset+octet-stream' }, body: bytes });
if (!patch.ok) return { stage: 'patch', status: patch.status, body: await patch.text() };
const fin = await fetch(`/api/v1/uploads/${sj.id}/finish`, { method: 'POST', headers: { 'Upload-Token': token, 'X-Requested-With': 'gallery' } });
const fj = await fin.json();
if (!fin.ok) return { stage: 'finish', status: fin.status, body: fj };
return fj;
"""


def real_suite(s: Suite, server: GalleryServer):
    b = s.b
    st = {"media": {}, "gaps": []}

    def setup_admin():
        b.add_authenticator()
        b.goto(s.url("/"))
        b.wait_route("/setup")
        check(server.token, "no setup token printed:\n" + "\n".join(server.out[-20:]))
        b.js("const f = $('form[data-form=setup-begin]'); fill(f.setup_token, %s); fill(f.username, 'admin'); fill(f.display_name, 'Admin'); return true;" % json.dumps(server.token))
        b.click("$('form[data-form=setup-begin] button[type=submit]')")
        b.wait_route("/settings/security", timeout=30)

    def upload_photos():
        out = []
        for name, o, gps in [("o1.jpg", 1, (59.9386, 30.3141)), ("o6.jpg", 6, (41.7151, 44.8271)), ("o3.jpg", 3, None), ("o8.jpg", 8, None)]:
            data = make_jpeg(o, gps, seed=o)
            r = b.js(UPLOAD_JS % {"b64": json.dumps(base64.b64encode(data).decode()), "name": json.dumps(name)}, timeout=120)
            check(r.get("media_id"), f"upload {name}: {r}")
            st["media"][o] = r["media_id"]
            out.append(f"{name}→{r['media_id']}")
        return ", ".join(out)

    def wait_preview(mid, timeout=90):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            last = b.js("const r = await fetch('/api/v1/media/%d/preview'); return r.status;" % mid)
            if last == 200:
                return True
            time.sleep(1)
        return last

    def edit_on_server():
        mid = st["media"][6]
        pv = wait_preview(mid)
        check(pv is True, f"preview of {mid} never became available (last status {pv})")
        detail = b.js("return await (await fetch('/api/v1/media/%d')).json();" % mid)
        b.goto(s.url(f"/edit/{mid}?from=%2F"))
        b.wait_route("/edit/:id")
        editor_ready(b, 40)
        info = js(b, "return { o: ed().history.current.orientation, basis: ed().history.current.basis, source: ed().source.kind, scale: ed().stage.view.scale };")
        check(info["o"] == 6, f"orientation {info} (detail.orientation {detail.get('orientation')})")
        wait(b, "magenta()", what="magenta square (raw top-left) drawn")
        m = js(b, "return magenta();")
        # Raw basis 1200 × 800: the magenta square is raw [0, 60)²; orientation 6 puts it top-right.
        stage = js(b, "const r = $('.editor-stage').getBoundingClientRect(); const v = ed().stage.view; return { x: r.left + v.rect.x, y: r.top + v.rect.y, w: v.rect.w, h: v.rect.h };")
        check(m["x"] > stage["x"] + stage["w"] * 0.8 and m["y"] < stage["y"] + stage["h"] * 0.2, f"magenta at {m} in {stage}: not top-right")
        steps = []
        # Rotate, red-eye, crop, straighten, colour — each saved and validated by the server.
        chord(b, CTRL, "r")
        saved(b, 30)
        steps.append(("rotate", js(b, "return ed().rev;")))
        b.click("$('[data-action=redeye]')")
        wait(b, "$('.editor-overlay[data-tool=redeye]')")
        m = js(b, "return magenta();")
        click_at(b, m["x"], m["y"])
        wait(b, "ed().tool.trial().redeye.length === 1")
        b.click("$('[data-action=tool-apply]')")
        saved(b, 30)
        c = js(b, "return ed().history.current.redeye[0];")
        check(0 <= c["x"] < 60 and 0 <= c["y"] < 60, f"red-eye raw {c}")
        steps.append(("redeye", js(b, "return ed().rev;")))
        b.click("$('[data-action=crop]')")
        wait(b, "ed().stage.view.mode === 'full'")
        js(b, "const t = ed().tool; const r = t.rect; t.rect = { x: r.x + r.w * 0.1, y: r.y + r.h * 0.1, w: r.w * 0.7, h: r.h * 0.6 }; return true;")
        b.click("$('[data-action=tool-apply]')")
        saved(b, 30)
        steps.append(("crop", js(b, "return ed().rev;")))
        b.click("$('[data-action=straighten]')")
        wait(b, "$('.editor-overlay[data-tool=straighten]')")
        b.js("const r = $('input[name=angle]'); r.value = '-12.3'; r.dispatchEvent(new Event('input', { bubbles: true })); return true;")
        b.click("$('[data-action=tool-apply]')")
        # Unsaved: the server renders the edit state (POST render-preview) before any save.
        wait(b, "ed().dirty && ['shown', 'mismatch', 'error'].includes($('.view-editor').dataset.serverRender)", 60, "render-preview outcome")
        rp = b.js("return [$('.view-editor').dataset.serverRender, $('.editor-server').getAttribute('src') || ''];")
        check(rp[0] == "shown" and rp[1].startswith("blob:"), f"render-preview of the unsaved straighten: {rp}")
        saved(b, 30)
        steps.append(("straighten", js(b, "return ed().rev;")))
        b.js("for (const [k, v] of [['exposure', '3.5'], ['saturation', '-6'], ['shadows', '12'], ['highlights', '-9.5']]) { const r = $(`input[name=${k}]`); r.value = v; r.dispatchEvent(new Event('input', { bubbles: true })); r.dispatchEvent(new Event('change', { bubbles: true })); } return true;")
        saved(b, 30)
        steps.append(("colour", js(b, "return ed().rev;")))
        b.click("$('[data-action=enhance]')")
        wait(b, "ed().history.undoLabel === 'editor.step.enhance'", 30, "enhance applied (POST /edits/enhance)")
        enh = js(b, "return ed().toEdits().adjustments;")
        saved(b, 30)
        steps.append(("enhance", js(b, "return ed().rev;")))
        server_doc = b.js("return (await (await fetch('/api/v1/media/%d')).json()).edits;" % mid)
        local = js(b, "return ed().toEdits();")
        check(server_doc == local, f"server holds {server_doc}, editor {local}")
        # What does the server render show?
        wait(b, "['shown', 'mismatch', 'error'].includes($('.view-editor').dataset.serverRender)", 60, "server render outcome")
        render = b.js("return [$('.view-editor').dataset.serverRender, norm($('[data-testid=render-status]').textContent)];")
        st["render"] = render
        check(render[0] == "shown", f"the server render does not match the edited geometry: {render}")
        revs = [r for _, r in steps]
        check(revs == sorted(revs) and len(set(revs)) == len(revs), f"revisions {steps}")
        return f"steps {steps}; render-preview {rp[0]}; server render: {render}; enhance → {enh}"

    def undo_revert_on_server():
        mid = st["media"][6]
        chord(b, CTRL, "z")
        saved(b, 30)
        b.click("$('[data-action=revert]')")
        b.wait("topDialog()")
        b.click("topDialog().querySelector('button.primary')")
        saved(b, 30)
        doc = b.js("return (await (await fetch('/api/v1/media/%d')).json()).edits;" % mid)
        check(doc is None, f"after revert the server holds {doc}")
        chord(b, CTRL, "z")
        saved(b, 30)
        doc2 = b.js("return (await (await fetch('/api/v1/media/%d')).json()).edits;" % mid)
        check(doc2 and doc2.get("crop"), f"undo of revert: {doc2}")
        return "undo, revert (edits null), undo revert"

    def conflict_on_server():
        mid = st["media"][1]
        pv = wait_preview(mid)
        check(pv is True, f"preview {pv}")
        b.goto(s.url(f"/edit/{mid}"))
        editor_ready(b, 40)
        # Someone else saves meanwhile.
        b.js("await fetch('/api/v1/media/%d/edits', { method: 'PUT', headers: { 'X-Requested-With': 'gallery', 'Content-Type': 'application/json' }, body: JSON.stringify({ edits: { version: 1, orientation: 3 } }) }); return true;" % mid)
        b.click("$('[data-action=flip-h]')")
        wait(b, "ed().dirty")
        b.click("$('[data-action=save]')")
        b.wait("byText('dialog[open] h2', 'Edited elsewhere')", timeout=20, what="conflict dialog")
        b.click("byText('dialog[open] button', 'Keep my version')")
        saved(b, 30)
        doc = b.js("return (await (await fetch('/api/v1/media/%d')).json()).edits;" % mid)
        check(doc == {"version": 1, "orientation": 2}, f"after overwrite {doc}")
        return f"412 edit_conflict → overwrite → {doc}"

    def versions_on_server():
        mid = st["media"][3]
        pv = wait_preview(mid)
        check(pv is True, f"preview {pv}")
        b.goto(s.url(f"/edit/{mid}"))
        b.wait_route("/edit/:id")
        editor_ready(b, 40)
        b.click("$('[data-action=more]')")
        b.click("byText('.menu [role=menuitem]', 'Upload an edited version')")
        b.wait("$('form[data-form=version]')")
        b64 = json.dumps(base64.b64encode(make_jpeg(1, None, size=(1200, 800), seed=9)).decode())
        b.js("const f = $('form[data-form=version]'); const bytes = Uint8Array.from(atob(%s), (c) => c.charCodeAt(0)); const dt = new DataTransfer(); dt.items.add(new File([bytes], 'o3_edited.jpg', { type: 'image/jpeg' })); f.file.files = dt.files; f.requestSubmit(); return true;" % b64)
        b.wait("byText('.toast', 'Edited version uploaded')", 60, "version uploaded")
        b.wait_route("/edit/:id")
        editor_ready(b, 40)
        files = b.js("return (await (await fetch('/api/v1/media/%d')).json()).files;" % mid)
        edited = [f for f in files if f["role"] == "edited"]
        check(edited and edited[-1]["current"], f"uploaded version not shown: {files}")
        b.click("$('[data-action=more]')")
        b.click("byText('.menu [role=menuitem]', 'Shown version')")
        b.wait("$('form[data-form=current-file]')")
        b.js("const f = $('form[data-form=current-file]'); f.querySelector('input[value=master]').checked = true; f.requestSubmit(); return true;")
        b.wait("byText('.toast', 'Shown version changed')", 30, "switched")
        files2 = b.js("return (await (await fetch('/api/v1/media/%d')).json()).files;" % mid)
        master = [f for f in files2 if f["role"] == "master"]
        check(master and master[0]["current"], f"master not shown after the switch: {files2}")
        return f"POST /versions → {edited[-1]['file_name']} shown; PATCH current_file → master"

    def date_and_location_on_server():
        mid = st["media"][3]
        b.goto(s.url(f"/edit/{mid}"))
        b.wait_route("/edit/:id")
        b.key("\ue034")
        b.wait("$('form[data-form=taken-at]')", timeout=20)
        b.js("const f = $('form[data-form=taken-at]'); fill(f.local, '2022-07-01T10:20:30'); fill(f.offset, '120'); f.requestSubmit(); return true;")
        b.wait("!topDialog()", timeout=20)
        d = b.js("return await (await fetch('/api/v1/media/%d')).json();" % mid)
        check(d["taken_at"]["local"] == "2022-07-01T10:20:30" and d["taken_at"]["offset_min"] == 120, f"taken_at {d['taken_at']}")
        loc = b.js("const r = await fetch('/api/v1/media/%d', { method: 'PATCH', headers: { 'X-Requested-With': 'gallery', 'Content-Type': 'application/json' }, body: JSON.stringify({ location: { lat: 38.7223, lon: -9.1393 } }) }); return [r.status, (await r.json()).location];" % mid)
        bulk = b.js("const r = await fetch('/api/v1/media/bulk', { method: 'POST', headers: { 'X-Requested-With': 'gallery', 'Content-Type': 'application/json' }, body: JSON.stringify({ media: [%d, %d], op: 'set_location', args: { location: { lat: 41.1579, lon: -8.6291 } } }) }); return [r.status, await r.json()];" % (st["media"][3], st["media"][8]))
        check(loc[0] == 200 and abs(loc[1]["lat"] - 38.7223) < 1e-6 and abs(loc[1]["lon"] + 9.1393) < 1e-6, f"PATCH location → {loc}")
        check(bulk[0] == 200 and bulk[1].get("affected") == 2, f"bulk set_location → {bulk}")
        after = b.js("return (await (await fetch('/api/v1/media/%d')).json()).location;" % st["media"][8])
        check(after and abs(after["lat"] - 41.1579) < 1e-6, f"bulk location not stored: {after}")
        return f"taken_at saved; PATCH location → {loc}; bulk set_location → {bulk}"

    def views_against_server():
        out = []
        for path, pattern in [("/people", "/people"), ("/people/unknown", "/people/unknown"), ("/people/suggestions", "/people/suggestions"),
                              ("/map/places", "/map/places"), (f"/map/media?bbox=-10,38,-8,42", "/map/media")]:
            state, code = b.settle(s.url(path), pattern, {"not_implemented"})
            out.append(f"{path}:{state}" + (f"({code})" if code else ""))
            if code:
                st["gaps"].append(f"{path} → {code}")
        # The map view handles a failing clusters call itself (notice, no error panel).
        b.goto(s.url("/map"))
        b.wait_route("/map")
        b.wait("$('.view-map').dataset.ready === 'true' || $('.view-map').dataset.clusters === 'error'", timeout=30, what="map ready")
        b.wait("['error'].includes($('.view-map').dataset.clusters) || /^\\d+$/.test($('.view-map').dataset.clusters)", timeout=30, what="clusters answered")
        mc = b.js("return [$('.view-map').dataset.clusters, $('.view-map').dataset.errorCode || null, $$('.map-cluster').length, $$('.leaflet-tile').length];")
        out.append(f"/map: clusters={mc[0]} ({mc[1]}), markers {mc[2]}, tile imgs {mc[3]}")
        tile = b.js("const r = await fetch('/api/v1/map/tiles/1/0/0'); return [r.status, r.headers.get('content-type'), r.ok ? null : (await r.text()).slice(0, 200)];")
        out.append(f"tile proxy {tile}")
        check(tile[0] in (200, 501, 503), f"tile proxy {tile}")
        cfg = b.js("const r = await fetch('/api/v1/map/config'); return [r.status, r.ok ? await r.json() : await r.text()];")
        out.append(f"map/config {cfg[0]}")
        for p in ["/people", "/faces/clusters", "/faces/suggestions", "/places?level=country", "/map/clusters?zoom=3", "/places/search?q=Lisbon", "/changes/head"]:
            r = b.js("const r = await fetch('/api/v1%s'); return [r.status, (await r.text()).slice(0, 160)];" % p)
            out.append(f"GET {p} → {r[0]}")
            check(r[0] in (200, 501), f"GET {p} → {r[0]} {r[1]}")
            if r[0] == 501:
                st["gaps"].append(f"GET {p} → {r[0]} {r[1]}")
        st["views"] = out
        return "; ".join(out)

    def people_flow_on_server():
        r = b.js("const r = await fetch('/api/v1/people', { method: 'POST', headers: { 'X-Requested-With': 'gallery', 'Content-Type': 'application/json' }, body: JSON.stringify({ name: 'Smoke Person', faces: [] }) }); return [r.status, await r.text()];")
        if r[0] != 201:
            check(r[0] == 501, f"POST /people → {r[0]} {r[1][:160]}")
            st["gaps"].append(f"POST /people → {r[0]} {r[1][:160]}")
            return f"POST /people → {r[0]} (people flow not exercised against the server)"
        pid = json.loads(r[1])["id"]
        b.goto(s.url(f"/people/{pid}"))
        b.wait_route("/people/:id")
        b.click("$('[data-action=rename-person]')")
        b.wait("topDialog() && topDialog().querySelector('input[name=value]')")
        b.js("fill(topDialog().querySelector('input[name=value]'), 'Smoke Renamed'); topDialog().querySelector('form').requestSubmit(); return true;")
        b.wait("norm($('main h1').textContent) === 'Smoke Renamed'", timeout=20)
        b.goto(s.url("/people"))
        b.wait_route("/people")
        names = b.js("return $$('.people-card-name').map((x) => norm(x.textContent));")
        check("Smoke Renamed" in names, f"people {names}")
        # The faces tab reads GET /people/{id}/faces?state=…
        b.goto(s.url(f"/people/{pid}?tab=faces"))
        b.wait_route("/people/:id")
        b.wait("$('[data-testid=person-faces]') && byText('main p.muted', 'No faces found.')", 20, "faces tab (empty)")
        return f"created + renamed person {pid}; list {names}; faces tab empty"

    s.step("setup (passkey)", setup_admin)
    s.step("upload photos through the resumable upload API", upload_photos)
    s.step("editor against the server: render-preview, enhance, every saved document accepted", edit_on_server)
    s.step("undo / revert / undo-revert on the server", undo_revert_on_server)
    s.step("edit conflict (412) → keep my version", conflict_on_server)
    s.step("edited version upload + version switch on the server", versions_on_server)
    s.step("date/time + location against the server", date_and_location_on_server)
    s.step("people / map / places views against the server", views_against_server)
    s.step("people create/rename against the server", people_flow_on_server)
    s.gaps = st["gaps"]


# ----------------------------------------------------------------------------- main

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--suite", choices=["mock", "real", "all"], default="all")
    ap.add_argument("--gallery", default=str(ROOT / "target" / "debug" / "gallery"))
    ap.add_argument("--port-base", type=int, default=0, help="use ports from N upwards instead of random free ones")
    ap.add_argument("--work", default=None, help="work directory (Firefox profile, server data); kept when given")
    args = ap.parse_args()

    tool = smoke.missing_tool(args.suite)
    if tool:
        print(f"SKIP: {tool} not found")
        return 2
    if args.port_base:
        counter = itertools.count(args.port_base + 1)
        smoke.free_port = lambda: next(counter)
    work = pathlib.Path(args.work) if args.work else pathlib.Path(tempfile.mkdtemp(prefix="gallery-web-8d-"))
    work.mkdir(parents=True, exist_ok=True)
    suites = []
    aborted = []

    def run_mock():
        with contextlib.ExitStack() as stack:
            srv = devserver.make_server(args.port_base or 0)
            threading.Thread(target=srv.serve_forever, daemon=True).start()
            stack.callback(srv.server_close)
            stack.callback(srv.shutdown)
            b = Browser(work)
            stack.callback(b.close)
            s = Suite("mock-8d", b, f"http://localhost:{srv.server_address[1]}")
            mock_suite(s)
            suites.append(s)

    def run_real():
        with contextlib.ExitStack() as stack:
            server = GalleryServer(args.gallery, work, stub=False)
            stack.callback(server.stop)
            b = Browser(work, ca_pem=server.ca)
            stack.callback(b.close)
            s = Suite("real-8d", b, server.origin)
            real_suite(s, server)
            suites.append(s)
        errs = [ln for ln in server.out if "ERROR" in ln or "panicked" in ln]
        if errs:
            print("server errors:\n  " + "\n  ".join(errs[-20:]))
        if any("panicked" in ln for ln in server.out):
            s.results.append(("server did not panic", False, next(ln for ln in server.out if "panicked" in ln), 0))

    def guarded(name, fn):
        try:
            fn()
        except Exception:
            aborted.append(name)
            print(f"  ABORTED {name}:\n{traceback.format_exc()}", flush=True)

    try:
        if args.suite in ("mock", "all"):
            print("mock-8d suite (tests/web/devserver.py)", flush=True)
            guarded("mock-8d", run_mock)
        if args.suite in ("real", "all"):
            if not pathlib.Path(args.gallery).exists():
                print(f"SKIP real-8d: {args.gallery} missing (cargo build -p gallery-server)")
            else:
                print("real-8d suite (gallery serve, real authentication)", flush=True)
                guarded("real-8d", run_real)
    finally:
        if not args.work:
            shutil.rmtree(work, ignore_errors=True)

    total = sum(len(s.results) for s in suites)
    failed = [(s.name, r) for s in suites for r in s.failed]
    print(f"\n{total - len(failed)}/{total} steps passed")
    for s in suites:
        for g in getattr(s, "gaps", []):
            print(f"  server gap [{s.name}]: {g}")
    for name, (label, _, detail, _) in failed:
        print(f"  FAILED [{name}] {label}: {detail.splitlines()[0] if detail else ''}")
    for name in aborted:
        print(f"  ABORTED [{name}] (see the traceback above)")
    if not suites and not aborted:
        print("nothing ran")
        return 2
    return 1 if failed or aborted else 0


if __name__ == "__main__":
    sys.exit(main())
