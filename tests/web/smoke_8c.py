#!/usr/bin/env python3
"""Smoke tests of the 8c views (events, tags, search, bulk organising, upload,
duplicates) on the shared harness of tests/web/smoke.py (headless Firefox over
Marionette + WebDriver BiDi; any console error or CSP violation fails a step).

Suites:
  mock  — tests/web/devserver.py + mock mode (web/mock/mock-8c.js, uploads.js)
  real  — `gallery serve` (debug build, passkey setup): uploads real
          JPEGs through the resumable protocol, then organises them

    python3 tests/web/smoke_8c.py                      # both suites
    python3 tests/web/smoke_8c.py --suite mock --port 8731
    python3 tests/web/smoke_8c.py --suite real --gallery target/debug/gallery

--port fixes the dev server port (default: a free one), --workdir the directory
for Firefox profiles and server state (default: a new temporary directory), so
several harness runs can go on side by side.
"""

import argparse
import contextlib
import hashlib
import json
import pathlib
import shutil
import sys
import tempfile
import threading
import time
import traceback
import urllib.parse

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import devserver  # noqa: E402
import smoke  # noqa: E402
from smoke import Browser, Failure, GalleryServer, Suite, check  # noqa: E402

# Downloads (the zip export) go to the work directory, never to ~/Downloads, and
# the "leave page?" prompt of in-flight uploads must not block reloads.
EXTRA_PREFS = {
    "browser.download.folderList": 2,
    "browser.download.useDownloadDir": True,
    "browser.download.always_ask_before_handling_new_types": False,
    "browser.helperApps.neverAsk.saveToDisk": "application/zip",
    "dom.disable_beforeunload": True,
}

# FIPS 180-2 / NIST vectors.
VECTORS = {
    "": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    "abc": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq": "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
    "abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu":
        "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1",
}
MILLION_A = "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"

MY_MODULES = [
    "/js/views/upload/sha256.js", "/js/views/upload/engine.js", "/js/views/upload/persist.js", "/js/views/upload/options.js",
    "/js/views/upload/dropzone.js", "/js/views/upload/indicator.js", "/js/views/upload/view.js",
    "/js/views/events/list.js", "/js/views/events/detail.js", "/js/views/events/noevent.js", "/js/views/events/actions.js",
    "/js/views/tags/tree.js", "/js/views/tags/detail.js", "/js/views/tags/editor.js", "/js/views/tags/actions.js", "/js/views/tags/model.js",
    "/js/views/search/searches.js", "/js/views/search/saved.js", "/js/views/search/edit.js", "/js/views/search/builder.js",
    "/js/views/search/adhoc.js", "/js/views/search/query.js", "/js/views/search/describe.js", "/js/views/search/sidebar.js",
    "/js/views/organize/boot.js", "/js/views/organize/bulk.js", "/js/views/organize/pickers.js", "/js/views/organize/export.js",
    "/js/views/organize/viewer-slots.js", "/js/views/organize/dnd.js", "/js/views/duplicates/duplicates.js",
    "/mock/mock-8c.js", "/mock/uploads.js",
]


def dialog_button(b, text):
    b.click(f"byText('dialog[open] button', {json.dumps(text)})")


def wait_toast(b, text, timeout=15):
    b.wait(f"byText('.toast', {json.dumps(text)})", timeout, f"toast {text!r}")
    # Toasts sit bottom-right, over menus opened near the edge: real clicks would hit them.
    b.js("$$('.toast').forEach((x) => x.remove()); return true;")


def set_files_js(selector, files_js):
    """JS putting Files (a JS array expression) on an <input type=file> and firing change."""
    return (f"const input = $({json.dumps(selector)}); const dt = new DataTransfer(); for (const f of ({files_js})) dt.items.add(f);"
            " input.files = dt.files; const n = input.files.length; input.dispatchEvent(new Event('change', { bubbles: true })); return n;")


def upload_rows(b):
    return b.js("return Object.fromEntries($$('.upload-row').map((r) => [norm(r.querySelector('.upload-name').textContent), r.dataset.status]));")


# ----------------------------------------------------------------------------- shared steps

def common_steps(s, b, real):
    """Steps that work in both suites (no assumptions about the data)."""

    def modules():
        res = b.js("const mods = %s; const bad = []; for (const m of mods) { try { await import(m); } catch (e) { bad.push(m + ': ' + e); } } return bad;" % json.dumps(MY_MODULES if not real else [m for m in MY_MODULES if not m.startswith('/mock/')]))
        check(not res, f"module errors: {res}")
        return f"{len(MY_MODULES)} modules"

    def sha256_vectors():
        res = b.js("""
          const { Sha256, sha256Hex } = await import('/js/views/upload/sha256.js');
          const vectors = %s;
          const out = { vectors: {}, chunked: [], subtle: [] };
          for (const [msg, want] of Object.entries(vectors)) out.vectors[msg.slice(0, 12)] = sha256Hex(msg) === want;
          const a = new Uint8Array(1000000).fill(97);
          const h = new Sha256(); for (let p = 0; p < a.length; p += 4093) h.update(a.subarray(p, p + 4093));
          out.million = h.hex() === %s;
          // Random data, odd chunkings, against crypto.subtle (whole-buffer digest).
          for (const n of [1, 55, 56, 63, 64, 65, 127, 128, 1000, 65537, 1048583]) {
            const buf = new Uint8Array(n); for (let i = 0; i < n; i += 65536) crypto.getRandomValues(buf.subarray(i, Math.min(n, i + 65536)));
            const want = Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256', buf)), (x) => x.toString(16).padStart(2, '0')).join('');
            for (const step of [1, 7, 64, 1000, 1 << 20]) {
              if (step === 1 && n > 70000) continue;
              const hh = new Sha256(); for (let p = 0; p < n; p += step) hh.update(buf.subarray(p, p + step));
              if (hh.hex() !== want) out.chunked.push(`${n}/${step}`);
            }
            out.subtle.push(n);
          }
          // The worker path: self-test cases and a streamed Blob.
          const { uploads } = await import('/js/views/upload/engine.js');
          const cases = [{ data: new TextEncoder().encode('abc'), chunk: 1 }, { data: new Uint8Array(200000).fill(97), chunk: 333 }];
          const res = await uploads.selftest(cases);
          out.worker = res[0] === %s && res[1] === sha256Hex(cases[1].data);
          const big = new Uint8Array(9 * 1024 * 1024 + 13); for (let i = 0; i < big.length; i += 65536) crypto.getRandomValues(big.subarray(i, Math.min(big.length, i + 65536)));
          const wantBig = Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256', big)), (x) => x.toString(16).padStart(2, '0')).join('');
          out.blob = (await uploads.hashBlob(new Blob([big]))) === wantBig;
          return out;
        """ % (json.dumps(VECTORS), json.dumps(MILLION_A), json.dumps(VECTORS["abc"])), timeout=120)
        check(all(res["vectors"].values()), f"FIPS vectors {res['vectors']}")
        check(res["million"], "one million 'a'")
        check(not res["chunked"], f"chunked mismatches {res['chunked']}")
        check(res["worker"], "worker self-test")
        check(res["blob"], "worker Blob (9 MiB, 3 slices) ≠ crypto.subtle")
        return f"{len(res['vectors'])} FIPS vectors + 1M×'a', {len(res['subtle'])} sizes × 5 chunkings vs crypto.subtle, worker + 9 MiB Blob"

    def query_roundtrip():
        res = b.js("""
          const q = await import('/js/views/search/query.js');
          const bad = [];
          for (const { op } of q.RULES) {
            const g = q.newGroup('all', [q.newRule(op)]);
            const ast = q.toAst(g);
            const back = q.toAst(q.fromAst(ast));
            if (JSON.stringify(ast) !== JSON.stringify(back)) bad.push(op);
          }
          for (const mode of ['all', 'any', 'none']) {
            const g = q.newGroup(mode, [q.newRule('flagged'), q.newGroup('any', [q.newRule('untagged'), q.newRule('no_event')])]);
            const ast = q.toAst(g);
            if (JSON.stringify(ast) !== JSON.stringify(q.toAst(q.fromAst(ast)))) bad.push('group ' + mode);
          }
          const f = q.adhocFromQuery(new URLSearchParams('q=дача море&kind=video&rating=3&flagged=1&from=2024-05-01&to=2024-05-31&tag=12&loc=1&junk=1'));
          const media = q.adhocToMedia(f);
          const ast = q.adhocToAst(f);
          return { bad, ops: q.RULES.length, media, astOps: ast.of.map((x) => x.op), search: q.adhocToSearch(f) };
        """)
        check(not res["bad"], f"AST round trip failed for {res['bad']}")
        m = res["media"]
        check(m.get("rating_min") == 3 and m.get("kind") == "video" and m.get("local_from") == "2024-05-01" and m.get("local_to") == "2024-06-01", f"media {m}")
        check(json.loads(m.get("query", "null")) == {"op": "has_location", "value": True} and "bbox" not in m, f"media query {m}")
        check(res["astOps"] == ["text", "text", "kind", "rating", "flagged", "taken", "tag", "has_location"], f"ast {res['astOps']}")
        return f"{res['ops']} criteria + all/any/none groups round-trip; ad-hoc → /media and → AST"

    def fold_matching():
        res = b.js("""
          const m = await import('/js/views/tags/model.js');
          return [m.foldKey('Ёлкино') === m.foldKey('елкино'), m.foldKey('Café') === 'cafe', m.foldKey('Йога') !== m.foldKey('Иога'), m.foldKey('ДАЧА') === 'дача'];
        """)
        check(all(res), f"foldKey {res}")
        return "ё=е, é=e, й≠и, case-insensitive"

    s.step("8c modules import", modules)
    s.step("SHA-256: FIPS vectors, chunking, crypto.subtle, worker", sha256_vectors)
    s.step("SearchQuery builder model round trip", query_roundtrip)
    s.step("Unicode-aware tag matching", fold_matching)


# ----------------------------------------------------------------------------- mock suite

def mock_steps(s):
    b = s.b
    st = {}

    def boot():
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        b.js("const p = await import('/js/views/upload/persist.js'); await p.clearAll(); return true;")
        return "mock admin"

    def mlog():
        return b.js("return (await import('/mock/mock-8c.js')).mockLog();")

    def events_list():
        b.click("$('nav#nav a[data-nav=events]')")
        h1 = b.wait_route("/events")
        b.wait("$$('.event-card').length >= 4", what="event cards")
        info = b.js("return { cards: $$('.event-card').length, years: $$('.events-year').map((x) => norm(x.textContent)), months: $$('.events-month').length, count: norm($('.view-events .view-header [role=status]').textContent), noEvent: !!$('[data-testid=no-event]'), cover: !!$('.event-card img.event-card-cover') };")
        check(info["years"] and info["months"] and info["noEvent"], f"list {info}")
        st["first_event"] = b.js("return Number($('.event-card').dataset.eventId);")
        return f"h1={h1!r}, {info['cards']} cards rendered, years {info['years'][:3]}, {info['count']}"

    def events_filter():
        b.js("fill($('[data-testid=events-filter]'), 'Белые'); return true;")
        b.wait("location.search === '?q=%D0%91%D0%B5%D0%BB%D1%8B%D0%B5' && $$('.event-card').length === 1", what="filtered to one card")
        name = b.js("return norm($('.event-card .event-card-name').textContent);")
        check(name == "Белые ночи", f"filtered {name!r}")
        b.js("fill($('[data-testid=events-filter]'), ''); return true;")
        b.wait("location.search === '' && $$('.event-card').length > 1", what="filter cleared")
        return "?q= in the URL, view updated in place"

    def events_merge():
        ids = b.js("return $$('.event-card').slice(1, 3).map((c) => Number(c.dataset.eventId));")
        for i in ids:
            b.click(f"$('.event-card[data-event-id=\"{i}\"] .event-card-check')")
        b.wait("!$('[data-action=merge-events]').hidden", what="merge button")
        b.click("$('[data-action=merge-events]')")
        b.wait("topDialog() && topDialog().querySelectorAll('input[name=into]').length === 2", what="merge dialog")
        dialog_button(b, "Merge")
        b.wait(f"!$('.event-card[data-event-id=\"{ids[1]}\"]')", what="merged event gone")
        log = [x for x in mlog() if x["path"] == "/events/merge"]
        check(log and log[-1]["body"]["into"] == ids[0], f"merge log {log}")
        return f"merged {ids[1]} into {ids[0]}"

    def event_detail_rename():
        b.click("$('.event-card a.event-card-link')")
        b.wait_route("/events/:id")
        b.wait("$('[data-testid=media-grid]') && $$('.media-tile').length > 0", what="event grid")
        st["event_id"] = b.js("return Number(location.pathname.split('/').pop());")
        b.click("$('[data-action=rename-event]')")
        b.wait("$('.event-title-input')", what="inline input")
        b.js("const i = $('.event-title-input'); i.value = 'Дача, июнь'; return true;")
        b.key("")  # Enter
        b.wait("norm($('h1.event-title').textContent) === 'Дача, июнь'", what="renamed heading")
        check(any(x["method"] == "PATCH" and x["body"].get("name") == "Дача, июнь" for x in mlog()), "PATCH name not sent")
        b.click("$('[data-action=edit-comment]')")
        b.wait("topDialog() && topDialog().querySelector('textarea')", what="comment dialog")
        b.js("fill(topDialog().querySelector('textarea'), 'Тёплый вечер'); return true;")
        dialog_button(b, "Save")
        b.wait("norm($('.event-comment').textContent) === 'Тёплый вечер'", what="comment shown")
        return f"event {st['event_id']}: inline rename + comment"

    def select_tiles(n):
        # Exactly the first n tiles selected (ctrl-click toggles).
        b.js("""const tiles = $$('.media-tile');
          tiles.forEach((t, i) => { if ((i < %d) !== t.classList.contains('selected')) t.dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true, clientX: 1, clientY: 1 })); });
          return true;""" % n)
        b.wait("$('[data-testid=bulk-bar]') && !$('[data-testid=bulk-bar]').hidden && $$('.media-tile.selected').length === %d" % n, what="bulk bar")

    def bulk_actions_present():
        select_tiles(1)
        acts = b.js("return $$('[data-testid=bulk-bar] [data-action]').map((x) => x.dataset.action);")
        want = {"tags.edit", "events.move", "events.splitSelected", "events.splitHere", "events.cover", "events.remove", "export.zip"}
        check(want <= set(acts), f"bulk actions {acts}")
        check("events.create" not in acts, "‘New event’ offered inside an event")
        return ", ".join(sorted(want))

    def bulk_cover_and_split():
        mid = b.js("return Number($('.media-tile.selected').dataset.id);")
        b.click("$('[data-testid=bulk-bar] [data-action=\"events.cover\"]')")
        wait_toast(b, "Event cover changed")
        check(any(x["path"].endswith("/primary") and x["body"]["media_id"] == mid for x in mlog()), "primary not sent")
        before = b.js("return $$('.media-tile').length;")
        select_tiles(1)
        b.click("$('[data-testid=bulk-bar] [data-action=\"events.splitHere\"]')")
        b.wait("topDialog() && topDialog().querySelector('input[name=value]')", what="split name prompt")
        b.js("fill(topDialog().querySelector('input[name=value]'), 'Вечер'); return true;")
        dialog_button(b, "Split")
        wait_toast(b, "New event with")
        split = [x for x in mlog() if x["path"].endswith("/split")]
        check(split and split[-1]["body"]["name"] == "Вечер" and split[-1]["body"]["media"], f"split log {split}")
        return f"cover {mid}; split moved {len(split[-1]['body']['media'])} of {before} loaded items"

    def bulk_move_to_new_event():
        select_tiles(2)
        b.click("$('[data-testid=bulk-bar] [data-action=\"events.move\"]')")
        b.wait("topDialog() && topDialog().querySelector('[data-testid=event-pick-new]')", what="event picker")
        b.wait("topDialog().querySelectorAll('.event-pick-item').length > 0", what="picker events")
        b.js("fill(topDialog().querySelector('[data-testid=event-pick-new]'), 'Новое событие'); return true;")
        dialog_button(b, "New event")
        wait_toast(b, "Event created with 2 items")
        created = [x for x in mlog() if x["method"] == "POST" and x["path"] == "/events"]
        check(created and len(created[-1]["body"]["media"]) == 2, f"create log {created}")
        return "picker → new event with the selection"

    def export_dialog():
        def open_dialog():
            select_tiles(1)
            b.click("$('[data-testid=bulk-bar] [data-action=\"export.zip\"]')")
            b.wait("topDialog() && topDialog().querySelector('select[name=variant]')", what="export dialog")

        def tickets():
            return [x for x in mlog() if x["path"] == "/export/tickets" and x["method"] == "POST"]

        def export_with(setup_js):
            """Opens the dialog, picks `current`, runs `setup_js` and exports; returns the request body."""
            n = len(tickets())
            open_dialog()
            b.js("fill(topDialog().querySelector('select[name=variant]'), 'current'); return true;")
            if setup_js:
                b.js(setup_js + " return true;")
            b.click("$('[data-action=export-go]')")
            wait_toast(b, "The download has started")
            t = tickets()
            check(len(t) == n + 1, f"one more ticket request: {t}")
            return t[-1]["body"]

        open_dialog()
        orig_meta = b.js("const i = topDialog().querySelector('input[name=include_metadata]'); return { disabled: i.disabled, hint: norm(i.closest('.field-inline').querySelector('.hint').textContent) };")
        check(orig_meta["disabled"] and "Originals are exported unchanged" in orig_meta["hint"], f"original: metadata switch {orig_meta}")
        hidden = b.js("return topDialog().querySelector('.export-current').hidden;")
        b.js("fill(topDialog().querySelector('select[name=variant]'), 'current'); return true;")
        shown = b.js("return !topDialog().querySelector('.export-current').hidden;")
        check(hidden and shown, "current-only options toggle")
        ui = b.js("""const d = topDialog(), q = (s) => d.querySelector(s);
          const vis = (n) => !q(`[name=${n}]`).closest('.field').hidden;
          const formats = [...q('select[name=format]').options].map((o) => o.value);
          const constraints = [...q('select[name=constraint]').options].map((o) => o.value);
          const before = { pixels: vis('pixels'), quality: vis('quality') };
          fill(q('select[name=constraint]'), 'width'); fill(q('select[name=format]'), 'jpeg');
          const after = { pixels: vis('pixels'), quality: vis('quality') };
          fill(q('select[name=format]'), 'bmp');
          const bmp = { disabled: q('input[name=include_metadata]').disabled, hint: norm(q('input[name=include_metadata]').closest('.field-inline').querySelector('.hint').textContent), quality: vis('quality') };
          return { formats, constraints, before, after, bmp };""")
        check(ui["formats"] == ["", "jpeg", "png", "tiff", "bmp"], f"formats {ui}")
        check(ui["constraints"] == ["original", "edge", "width", "height"], f"constraints {ui}")
        check(ui["before"] == {"pixels": False, "quality": False}, f"defaults hide pixels and quality: {ui}")
        check(ui["after"] == {"pixels": True, "quality": True}, f"width + JPEG show pixels and quality: {ui}")
        check(ui["bmp"]["disabled"] and "without metadata" in ui["bmp"]["hint"] and not ui["bmp"]["quality"], f"BMP: {ui}")
        dialog_button(b, "Cancel")
        b.wait("!topDialog()", what="dialog closed")

        q = "const q = (s) => topDialog().querySelector(s);"
        body = export_with("")
        check(body["options"] == {"variant": "current", "include_metadata": True} and len(body["media"]) == 1, f"defaults: {body}")
        body = export_with(q + " fill(q('select[name=format]'), 'png'); fill(q('select[name=constraint]'), 'width'); fill(q('input[name=pixels]'), '800');")
        check(body["options"] == {"variant": "current", "format": "png", "max_width": 800, "include_metadata": True}, f"png/width: {body}")
        body = export_with(q + " fill(q('select[name=format]'), 'tiff'); fill(q('select[name=constraint]'), 'edge'); fill(q('input[name=pixels]'), '1024');")
        check(body["options"] == {"variant": "current", "format": "tiff", "max_dimension": 1024, "include_metadata": False}, f"tiff/edge: {body}")
        body = export_with(q + " fill(q('select[name=format]'), 'jpeg'); fill(q('select[name=constraint]'), 'height'); fill(q('input[name=pixels]'), '600'); fill(q('input[name=quality]'), '75'); q('input[name=include_metadata]').click();")
        check(body["options"] == {"variant": "current", "format": "jpeg", "max_height": 600, "quality": 75, "include_metadata": False}, f"jpeg/height: {body}")
        # Out-of-range values in controls that no longer apply do not block the export.
        body = export_with(q + " fill(q('select[name=constraint]'), 'width'); fill(q('input[name=pixels]'), '0'); fill(q('select[name=constraint]'), 'original');"
                           " fill(q('select[name=format]'), 'jpeg'); fill(q('input[name=quality]'), '500'); fill(q('select[name=format]'), 'png');")
        check(body["options"] == {"variant": "current", "format": "png", "include_metadata": True}, f"stale invalid values: {body}")
        n = len(tickets())
        open_dialog()
        b.js("const q = (s) => topDialog().querySelector(s); fill(q('select[name=variant]'), 'current'); fill(q('select[name=constraint]'), 'edge');"
             " fill(q('input[name=pixels]'), '-5'); fill(q('select[name=variant]'), 'original'); return true;")
        b.click("$('[data-action=export-go]')")
        wait_toast(b, "The download has started")
        t = tickets()
        check(len(t) == n + 1 and t[-1]["body"]["options"] == {"variant": "original"}, f"original: {t[-1:]}")
        check(not any(x["path"] == "/export" for x in mlog()), "the in-memory POST /export path must be gone")
        return "options toggle; format/size/quality/metadata request bodies; POST /export/tickets → browser download"

    def drag_to_sidebar():
        select_tiles(2)
        ids = b.js("return $$('.media-tile.selected').map((t) => Number(t.dataset.id));")
        b.js("""
          const tile = $('.media-tile.selected');
          tile.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'mouse', button: 0 }));
          const dt = new DataTransfer();
          tile.dispatchEvent(new DragEvent('dragstart', { bubbles: true, dataTransfer: dt }));
          const nav = $('nav#nav a[data-nav=events]');
          nav.dispatchEvent(new DragEvent('dragover', { bubbles: true, cancelable: true, dataTransfer: dt }));
          nav.dispatchEvent(new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer: dt }));
          tile.dispatchEvent(new DragEvent('dragend', { bubbles: true, dataTransfer: dt }));
          window.__dragged = { draggable: tile.draggable, types: Array.from(dt.types) };
          return true;""")
        b.wait("topDialog() && topDialog().querySelectorAll('.event-pick-item').length > 0", what="event picker from the drop")
        target = b.js("return Number(topDialog().querySelector('.event-pick-item').dataset.eventId);")
        b.click("topDialog().querySelector('.event-pick-item')")
        wait_toast(b, "2 items moved to")
        info = b.js("return window.__dragged;")
        check(info["draggable"] and "application/x-gallery-media+json" in info["types"], f"drag data {info}")
        return f"dragged {ids} onto Events → moved to event {target}"

    def viewer_slots():
        mid = b.js("return Number($('.media-tile').dataset.id);")
        b.goto(s.url(f"/events/{st['event_id']}?view={mid}"))
        b.wait("$('[data-slot=tags]') && $('[data-slot=event]')", timeout=20, what="viewer slots")
        before = b.js("return $$('[data-slot=tags] .tag-chip').length;")
        b.js("fill($('[data-slot=tags] [data-testid=tag-input]'), 'йог'); return true;")
        b.wait("byText('[data-slot=tags] .tag-suggest-item', 'Йога')", what="suggestion Йога")
        b.click("byText('[data-slot=tags] .tag-suggest-item', 'Йога')")
        b.wait(f"$$('[data-slot=tags] .tag-chip').length === {before + 1}", what="chip added")
        b.click("$('[data-slot=tags] .tag-chip[data-tag-id=\"20\"] .tag-chip-remove')")
        b.wait(f"$$('[data-slot=tags] .tag-chip').length === {before}", what="chip removed")
        ev = b.js("return norm($('[data-slot=event]').textContent);")
        b.key("")  # Escape closes the viewer
        b.wait("!location.search.includes('view=')", what="viewer closed")
        return f"tag chip attach/detach through the viewer; event slot: {ev[:40]!r}"

    def no_event_bucket():
        before = len([x for x in mlog() if x["path"] == "/searches"])
        b.goto(s.url("/events/none"))
        b.wait_route("/events/:id")
        b.wait("$('.view-no-event [data-testid=media-grid]') && $$('.view-no-event .media-tile').length > 0", what="no-event grid with tiles")
        info = b.js("""const g = $('.view-no-event [data-testid=media-grid]')._grid;
          const items = g.source.segments.flatMap((x) => x.items || []);
          return { query: g.source.filters.query, n: items.length, withEvent: items.filter((x) => x.event_id).length };""")
        check(json.loads(info["query"]) == {"op": "no_event"}, f"grid query {info}")
        check(info["n"] > 0 and info["withEvent"] == 0, f"items {info}")
        check(not b.js("return !!$('[data-action=create-no-event-search]');"), "no saved-search setup any more")
        check(len([x for x in mlog() if x["path"] == "/searches"]) == before, "no saved search created")
        return f"/media?query={info['query']}: {info['n']} items, none in an event"

    def event_delete():
        b.goto(s.url(f"/events/{st['event_id']}"))
        b.wait_route("/events/:id")
        b.click("$('[data-testid=event-menu]')")
        b.click("byText('.menu button', 'Delete event')")
        b.wait("topDialog() && byText('dialog[open] p', 'stay in the library')", what="delete confirmation")
        dialog_button(b, "Delete")
        b.wait_route("/events")
        check(any(x["method"] == "DELETE" and x["path"] == f"/events/{st['event_id']}" for x in mlog()), "DELETE not sent")
        return "deleted; media stay"

    def tags_tree():
        b.click("$('nav#nav a[data-nav=tags]')")
        b.wait_route("/tags")
        b.wait("$$('.tag-row').length >= 5", what="tag rows")
        roots = b.js("return $$('.tag-row[aria-level=\"1\"] .tag-name').map((x) => x.textContent);")
        check("Места" in roots and "Йога" in roots, f"roots {roots}")
        b.js("$('.tag-row[data-tag-id=\"13\"]').focus(); return true;")
        b.key("")  # ArrowRight expands
        b.wait("$('.tag-row[data-tag-id=\"13\"]').getAttribute('aria-expanded') === 'true' && $('.tag-row[data-tag-id=\"17\"]')", what="expanded Места")
        counts = b.js("return norm($('.tag-row[data-tag-id=\"13\"] .tag-counts').textContent);")
        b.key("")  # ArrowLeft collapses
        b.wait("$('.tag-row[data-tag-id=\"13\"]').getAttribute('aria-expanded') === 'false'", what="collapsed")
        b.js("fill($('[data-testid=tags-filter]'), 'елк'); return true;")
        b.wait("$('.tag-row[data-tag-id=\"17\"]') && $$('.tag-row').length === 2", what="filter елк → Места/Ёлкино")
        b.js("fill($('[data-testid=tags-filter]'), ''); return true;")
        return f"roots {roots}; Места counts {counts!r}; filter ё/е"

    def tags_create_nested():
        b.click("$('[data-action=new-tag]')")
        b.wait("topDialog() && topDialog().querySelector('input[name=value]')", what="new tag prompt")
        b.js("fill(topDialog().querySelector('input[name=value]'), 'Места / Москва / Арбат'); return true;")
        dialog_button(b, "Create")
        wait_toast(b, "Места/Москва/Арбат")
        made = [x for x in mlog() if x["path"] == "/tags" and x["method"] == "POST"]
        check(made and made[-1]["body"] == {"path": "Места/Москва/Арбат"}, f"create {made}")
        return "path entry creates missing levels"

    def tags_drag_reparent():
        b.wait("$('.tag-row[data-tag-id=\"20\"]') && $('.tag-row[data-tag-id=\"24\"]')", what="rows")
        b.js("""
          const src = $('.tag-row[data-tag-id="20"]'), dst = $('.tag-row[data-tag-id="24"]');
          const dt = new DataTransfer();
          src.dispatchEvent(new DragEvent('dragstart', { bubbles: true, dataTransfer: dt }));
          dst.dispatchEvent(new DragEvent('dragover', { bubbles: true, cancelable: true, dataTransfer: dt }));
          dst.dispatchEvent(new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer: dt }));
          src.dispatchEvent(new DragEvent('dragend', { bubbles: true, dataTransfer: dt }));
          return true;""")
        wait_toast(b, "Tag moved: Природа/Йога")
        b.wait("$('.tag-row[data-tag-id=\"20\"][aria-level=\"2\"]')", what="Йога under Природа")
        return "drag Йога onto Природа"

    def tags_move_dialog_and_rename():
        b.click("$('.tag-row[data-tag-id=\"20\"] .tag-menu')")
        b.click("byText('.menu button', 'Move to…')")
        b.wait("topDialog() && topDialog().querySelector('[data-root]')", what="move dialog")
        b.click("topDialog().querySelector('[data-root]')")
        wait_toast(b, "Tag moved: Йога")
        b.wait("$('.tag-row[data-tag-id=\"20\"][aria-level=\"1\"]')", what="Йога at the top level")
        time.sleep(0.5)
        b.click("$('.tag-row[data-tag-id=\"20\"] .tag-menu')")
        b.click("byText('.menu button', 'Rename')")
        b.wait("topDialog() && topDialog().querySelector('input[name=value]')", what="rename prompt")
        b.js("fill(topDialog().querySelector('input[name=value]'), 'Йога и пилатес'); return true;")
        dialog_button(b, "Save")
        b.wait("byText('.tag-row[data-tag-id=\"20\"] .tag-name', 'Йога и пилатес')", what="renamed")
        return "move to top level via dialog; rename"

    def tags_merge():
        b.click("$('.tag-row[data-tag-id=\"23\"] .tag-check')") if b.js("return !!$('.tag-row[data-tag-id=\"23\"]');") else None
        if not b.js("return !!$('.tag-row[data-tag-id=\"23\"]');"):
            b.js("$('.tag-row[data-tag-id=\"21\"]').focus(); return true;")
            b.key("")
            b.wait("$('.tag-row[data-tag-id=\"23\"]')", what="Люди expanded")
            b.click("$('.tag-row[data-tag-id=\"23\"] .tag-check')")
        b.wait("!$('[data-action=merge-tags]').hidden", what="merge button")
        b.click("$('[data-action=merge-tags]')")
        b.wait("topDialog() && topDialog().querySelector('[data-testid=tag-choose-search]')", what="merge target dialog")
        b.js("fill(topDialog().querySelector('[data-testid=tag-choose-search]'), 'анн'); return true;")
        b.wait("topDialog().querySelector('.tag-choose-item[data-tag-id=\"22\"]')", what="Анна suggested")
        b.click("topDialog().querySelector('.tag-choose-item[data-tag-id=\"22\"]')")
        b.wait("topDialog() && byText('dialog[open] p', 'Люди/Анна')", what="merge confirmation")
        dialog_button(b, "Merge")
        wait_toast(b, "Merged into")
        merged = [x for x in mlog() if x["path"] == "/tags/merge"]
        check(merged and merged[-1]["body"] == {"tags": [23], "into": 22}, f"merge {merged}")
        return "Иван merged into Анна"

    def tags_delete_subtree():
        b.wait("!$('.tag-row[data-tag-id=\"23\"]')", what="merged tag gone")
        time.sleep(0.5)
        b.click("$('.tag-row[data-tag-id=\"13\"] .tag-menu')")
        b.wait("$('.menu')", what="row menu")
        b.click("byText('.menu button', 'Delete…')")
        b.wait("topDialog() && byText('dialog[open] p', 'below it')", what="subtree confirmation")
        msg = b.js("return norm(topDialog().querySelector('.dialog-body p').textContent);")
        confirm = b.js("return norm(topDialog().querySelector('button.danger').textContent);")
        dialog_button(b, confirm)
        b.wait("!$('.tag-row[data-tag-id=\"13\"]')", what="Места gone")
        return f"{confirm!r}: {msg[:90]}…"

    def tag_detail():
        b.goto(s.url("/tags/12"))
        b.wait_route("/tags/:id")
        b.wait("$('[data-testid=media-grid]')", what="tag grid")
        crumbs = b.js("return norm($('.tag-crumbs').textContent);")
        check("Albums" in crumbs and "Дача" in crumbs, f"crumbs {crumbs!r}")
        return crumbs

    def tag_editor_tristate():
        b.js("(async () => { const { api } = await import('/js/core/api.js'); const { openTagEditor } = await import('/js/views/tags/editor.js'); window.__te = openTagEditor({ api, ids: [100001, 100002, 100003, 100008] }); })(); return true;")
        b.wait("topDialog() && topDialog().querySelectorAll('.tag-editor-row').length >= 2", what="tri-state rows")
        rows = b.js("return $$('dialog[open] .tag-editor-row').map((r) => [norm(r.querySelector('.tag-editor-name').textContent), r.dataset.state, r.querySelector('input').indeterminate]);")
        check(any(r[1] == "some" and r[2] for r in rows), f"no mixed row: {rows}")
        # Uncheck the first mixed tag (some → none), add Ёлкино by typing "елк" + Enter, create a new tag.
        mixed = next(r for r in rows if r[1] == "some")
        b.click(f"byText('dialog[open] .tag-editor-row', {json.dumps(mixed[0])}).querySelector('input')")
        b.click(f"byText('dialog[open] .tag-editor-row', {json.dumps(mixed[0])}).querySelector('input')")
        state = b.js(f"return byText('dialog[open] .tag-editor-row', {json.dumps(mixed[0])}).dataset.state;")
        b.js("fill(topDialog().querySelector('[data-testid=tag-input]'), 'cafe'); return true;")
        b.wait("byText('dialog[open] .tag-suggest-item', 'Café de Flore')", what="Café suggestion for 'cafe'")
        b.js("topDialog().querySelector('[data-testid=tag-input]').focus(); return true;")
        b.key("")
        b.wait("byText('dialog[open] .tag-editor-row', 'Café de Flore')", what="Café row")
        b.js("fill(topDialog().querySelector('[data-testid=tag-input]'), 'Свежий/Тег'); return true;")
        b.wait("byText('dialog[open] .tag-suggest-item', 'Create')", what="create option")
        b.key("")
        b.wait("byText('dialog[open] .tag-editor-row', 'Свежий/Тег')", what="created tag row")
        b.click("$('[data-action=apply-tags]')")
        wait_toast(b, "Tags updated on 4 items")
        tags = b.js("const { api } = await import('/js/core/api.js'); const out = {}; for (const id of [100001, 100002, 100003, 100008]) out[id] = (await api.get('/media/' + id)).tags.map((x) => x.id); return out;")
        check(all(19 in v for v in tags.values()), f"Café not on all: {tags}")
        return f"rows {[(r[0], r[1]) for r in rows]}; {mixed[0]} → {state}; after: {tags}"

    def searches_page():
        b.click("$('nav#nav a[data-nav=searches]')")
        b.wait_route("/searches")
        b.wait("$$('.saved-search').length >= 1 && $('[data-testid=nav-searches]')", what="saved list + sidebar")
        side = b.js("return $$('[data-testid=nav-searches] a[data-search-id]').map((a) => norm(a.textContent));")
        return f"sidebar: {side}"

    def adhoc_search():
        b.js("fill($('[data-testid=adhoc-text]'), 'Дача'); return true;")
        b.wait("new URLSearchParams(location.search).get('q') === 'Дача' && $('.search-results [data-testid=media-grid]')", what="?q= + results grid")
        b.click("$('[data-testid=adhoc-add]')")
        b.click("byText('.menu button', 'Has location')")
        b.wait("new URLSearchParams(location.search).get('loc') === '1' && $('.adhoc-chip[data-filter=loc]')", what="loc chip")
        b.click("$('[data-testid=adhoc-add]')")
        b.click("byText('.menu button', 'Media type')")
        b.wait("topDialog() && topDialog().querySelector('select[name=kind]')", what="kind dialog")
        b.js("fill(topDialog().querySelector('select[name=kind]'), 'video'); return true;")
        dialog_button(b, "OK")
        b.wait("new URLSearchParams(location.search).get('kind') === 'video'", what="kind in URL")
        b.js("history.back(); return true;")
        b.wait("!new URLSearchParams(location.search).has('kind') && !$('.adhoc-chip[data-filter=kind]')", what="Back removes the chip")
        b.js("history.forward(); return true;")
        b.wait("$('.adhoc-chip[data-filter=kind]')", what="Forward restores it")
        url = b.js("return location.search;")
        # Criteria /media has no plain parameter for travel as ?query=<SearchQuery>.
        b.click("$('[data-testid=adhoc-add]')")
        b.click("byText('.menu button', 'Not in an event')")
        b.wait("new URLSearchParams(location.search).get('noevent') === '1' && $('.adhoc-chip[data-filter=noevent]')", what="no-event chip")
        b.click("$('[data-testid=adhoc-add]')")
        b.click("byText('.menu button', 'Rating at most')")
        b.wait("topDialog() && topDialog().querySelector('select[name=rating]')", what="rating dialog")
        b.js("fill(topDialog().querySelector('select[name=rating]'), '2'); return true;")
        dialog_button(b, "OK")
        b.wait("new URLSearchParams(location.search).get('rmax') === '2' && $('.adhoc-chip[data-filter=rmax]')", what="rating-at-most chip")
        b.wait("$('.search-results [data-testid=media-grid]') && $('.search-results [data-testid=media-grid]')._grid.source.filters.query", what="grid with ?query=")
        q = json.loads(b.js("return $('.search-results [data-testid=media-grid]')._grid.source.filters.query;"))
        ops = sorted(x["op"] + (":" + x.get("cmp", "") if x["op"] == "rating" else "") for x in q.get("of", [q]))
        check("no_event" in ops and "rating:lte" in ops and "has_location" in ops, f"query {q}")
        check(not any(x["path"] == "/searches" and x["method"] == "POST" for x in mlog()), "no saved search created")
        for k in ("rmax", "noevent"):
            b.click(f"$('.adhoc-chip[data-filter={k}] button')")
            b.wait(f"!new URLSearchParams(location.search).has('{k}')", what=f"{k} chip removed")
        # An administrator's hidden-items chip (GET /media hidden=); "Save as search" leaves
        # it out and says so.
        b.click("$('[data-testid=adhoc-add]')")
        b.click("byText('.menu button', 'Only hidden items')")
        b.wait("new URLSearchParams(location.search).get('hidden') === 'only' && $('.adhoc-chip[data-filter=hidden]')", what="hidden chip")
        b.wait("$('.search-results [data-testid=media-grid]') && $('.search-results [data-testid=media-grid]')._grid.source.filters.hidden === 'only'", what="grid with hidden=only")
        b.click("$('[data-action=save-adhoc]')")
        b.wait_route("/searches/new")
        b.wait("$$('.toast').some((x) => x.textContent.includes('hidden-items filter is not saved'))", what="not-saved notice")
        ast = b.js("return new URLSearchParams(location.search).get('ast');")
        check("hidden" not in ast and '"kind"' in ast, f"builder AST {ast}")
        b.js("history.back(); return true;")
        b.wait_route("/searches")
        b.wait("$('.adhoc-chip[data-filter=hidden]')", what="back on the search with the hidden chip")
        b.click("$('.adhoc-chip[data-filter=hidden] button')")
        b.wait("!new URLSearchParams(location.search).has('hidden') && !$('.adhoc-chip[data-filter=hidden]')", what="hidden chip removed")
        return f"URL {url}; query criteria {ops}; hidden chip not saved"

    def save_adhoc_and_builder():
        b.click("$('[data-action=save-adhoc]')")
        b.wait_route("/searches/new")
        b.wait("$$('.search-rule').length >= 3", what="builder prefilled")
        ops = b.js("return $$('.search-rule').map((r) => r.dataset.op);")
        b.js("fill($('input[name=name]'), 'Видео с дачи'); return true;")
        # Add a nested "any" group with a date criterion between two dates and a rating ≤ rule.
        b.click("$$('[data-action=add-group]')[0]")
        b.wait("$('.search-subgroup')", what="subgroup")
        b.js("""
          const sub = $('.search-subgroup');
          const sel = sub.querySelector('select[data-field=op]'); fill(sel, 'taken');
          return true;""")
        b.wait("$('.search-subgroup select[aria-label=\"Date taken\"]')", what="taken editor")
        b.js("fill($('.search-subgroup select[aria-label=\"Date taken\"]'), 'between'); return true;")
        b.wait("$('.search-subgroup input[data-field=until]')", what="until input")
        b.click("$('button[type=submit]')")
        b.wait("$('.search-rule.invalid')", what="incomplete rule flagged")
        b.js("fill($('.search-subgroup input[data-field=date]'), '2024-05-01'); fill($('.search-subgroup input[data-field=until]'), '2024-05-31'); return true;")
        b.click("$('button[type=submit]')")
        b.wait_route("/searches/:id")
        made = [x for x in mlog() if x["path"] == "/searches" and x["method"] == "POST"][-1]
        st["search_id"] = b.js("return Number(location.pathname.split('/').pop());")
        b.wait(f"$('[data-testid=nav-searches] a[data-search-id=\"{st['search_id']}\"]')", what="new search in the sidebar")
        q = made["body"]["query"]
        check(q["op"] == "all" and any(x.get("op") == "any" for x in q["of"]), f"query {q}")
        return f"prefilled {ops}; saved {json.dumps(q, ensure_ascii=False)[:120]}…"

    def edit_and_delete_search():
        b.click("$('[data-action=edit-search]')")
        b.wait_route("/searches/:id/edit")
        b.js("fill($('select[data-field=group-mode]'), 'none'); return true;")
        b.click("$('button[type=submit]')")
        b.wait_route("/searches/:id")
        patched = [x for x in mlog() if x["method"] == "PATCH" and x["path"] == f"/searches/{st['search_id']}"][-1]
        check(patched["body"]["query"]["op"] == "not", f"none group → {patched['body']['query']}")
        b.click("$('.view-saved-search .view-header [aria-haspopup=menu]')")
        b.click("byText('.menu button', 'Delete')")
        dialog_button(b, "Delete")
        b.wait_route("/searches")
        b.wait(f"!$('[data-testid=nav-searches] a[data-search-id=\"{st['search_id']}\"]')", what="gone from the sidebar")
        return "match none → {op:not, of:{op:any}}; deleted"

    def event_reads():
        return b.js("return (await import('/mock/library.js')).readLog().filter((r) => r.path === '/events').map((r) => Object.fromEntries(new URLSearchParams(r.query)));")

    def events_order():
        try:
            return events_order_steps()
        finally:
            # Whatever happened: later steps expect the default (newest first).
            b.js("localStorage.removeItem('gallery.events.order'); return true;")

    def events_order_steps():
        b.goto(s.url("/events"))
        b.wait_route("/events")
        b.wait("$$('.event-card').length >= 4 && $('[data-testid=events-order]')", what="event cards + order toggle")
        btn = b.js("return { order: $('[data-testid=events-order]').dataset.order, text: norm($('[data-testid=events-order]').textContent) };")
        check(btn == {"order": "desc", "text": "↓ Newest first"}, f"toggle {btn}")
        check(event_reads()[-1].get("order") == "desc", f"/events query {event_reads()[-1]}")
        expect = b.js("const m = await import('/js/core/api.js'); return { asc: (await m.api.get('/events', { query: { order: 'asc', limit: 3 } })).items.map((e) => e.id), desc: (await m.api.get('/events', { query: { order: 'desc', limit: 3 } })).items.map((e) => e.id) };")
        check(expect["asc"] != expect["desc"], f"mock order {expect}")
        first = lambda: b.js("return $$('.event-card').slice(0, 3).map((c) => Number(c.dataset.eventId));")
        check(first() == expect["desc"], f"newest first: {first()} vs {expect['desc']}")
        b.click("$('[data-testid=events-order]')")
        b.wait(f"$('[data-testid=events-order]').dataset.order === 'asc' && JSON.stringify($$('.event-card').slice(0, 3).map((c) => Number(c.dataset.eventId))) === {json.dumps(json.dumps(expect['asc'], separators=(',', ':')))}", 15, "oldest first")
        check(event_reads()[-1].get("order") == "asc", f"/events query {event_reads()[-1]}")
        years = b.js("return $$('.events-year').map((x) => norm(x.textContent)).filter((y) => /^\\d{4}$/.test(y));")
        check(years == sorted(years) and len(years) >= 1, f"years ascending {years}")
        # Remembered by the browser: a fresh visit lists oldest first.
        b.goto(s.url("/events"))
        b.wait_route("/events")
        b.wait(f"$('[data-testid=events-order]').dataset.order === 'asc' && JSON.stringify($$('.event-card').slice(0, 3).map((c) => Number(c.dataset.eventId))) === {json.dumps(json.dumps(expect['asc'], separators=(',', ':')))}", 15, "still oldest first after a reload")
        check(event_reads()[-1].get("order") == "asc", f"/events query after reload {event_reads()[-1]}")
        # The name filter keeps the order.
        b.js("fill($('[data-testid=events-filter]'), 'Event'); return true;")
        b.wait("location.search.startsWith('?q=')", what="filtered")
        b.wait("(await import('/mock/library.js')).readLog().filter((r) => r.path === '/events').pop().query.includes('q=Event')", what="filtered request")
        check(event_reads()[-1].get("order") == "asc", f"filtered /events query {event_reads()[-1]}")
        b.js("fill($('[data-testid=events-filter]'), ''); return true;")
        b.wait("location.search === ''", what="filter cleared")
        b.click("$('[data-testid=events-order]')")
        b.wait(f"$('[data-testid=events-order]').dataset.order === 'desc' && JSON.stringify($$('.event-card').slice(0, 3).map((c) => Number(c.dataset.eventId))) === {json.dumps(json.dumps(expect['desc'], separators=(',', ':')))}", 15, "newest first again")
        check(b.js("return localStorage.getItem('gallery.events.order');") is None, "desc should clear the stored preference")
        return f"desc {expect['desc']} ⇄ asc {expect['asc']}; asc remembered across a reload and kept by the filter"

    def search_offline_folder():
        DIR = "Дача & друзья #1 (50%)"
        ast = {"op": "all", "of": [{"op": "offline", "value": True}, {"op": "folder", "root": 2, "path": DIR, "recursive": True}]}
        res = b.js("""const q = await import('/js/views/search/query.js'); const d = await import('/js/views/search/describe.js');
          const ast = %s;
          return { back: q.toAst(q.fromAst(ast)), text: d.describe(ast),
                   root: d.describe({ op: 'folder', root: 1, path: '' }), rootAll: d.describe({ op: 'folder', root: 1, path: '', recursive: true }),
                   online: d.describe({ op: 'not', of: { op: 'offline', value: false } }),
                   bad: q.validate(q.fromAst({ op: 'folder', root: null, path: 'a/' })).length };""" % json.dumps(ast))
        check(res["back"] == ast, f"round trip {res['back']}")
        check(res["text"] == f"File missing and In folder “{DIR}” of library folder 2 or its subfolders", f"describe {res['text']!r}")
        check(res["root"] == "Directly in library folder 1" and res["rootAll"] == "Anywhere in library folder 1" and res["online"] == "not File present", f"describe {res}")
        check(res["bad"] == 1, f"an incomplete folder rule validated: {res['bad']}")
        # The builder edits both criteria and saves them unchanged.
        b.goto(s.url("/searches/new?" + urllib.parse.urlencode({"ast": json.dumps(ast, ensure_ascii=False)})))
        b.wait_route("/searches/new")
        b.wait("$('.search-rule[data-op=offline]') && $('.search-rule[data-op=folder]')", what="offline + folder rules")
        b.wait("$('select[data-field=folder]').options.length > 3", what="folder options from /media/folders")
        state = b.js("""const sel = $('select[data-field=folder]');
          return { value: JSON.parse(sel.value), label: norm(sel.selectedOptions[0].textContent), rec: $('input[data-field=recursive]').checked,
                   offline: $('.search-rule[data-op=offline] select:not([data-field=op])').value,
                   opts: [...sel.options].slice(1).map((o) => JSON.parse(o.value)) };""")
        check(state["value"] == [2, DIR] and state["label"] == f"Library folder 2 / {DIR}" and state["rec"] and state["offline"] == "true", f"builder {state}")
        check([1, "2024/05"] in state["opts"] and [1, ""] in state["opts"], f"folder options {state['opts'][:6]}…")
        n0 = len(mlog())
        b.js("fill($('input[name=name]'), 'Нет файла в 2024/05'); fill($('select[data-field=folder]'), JSON.stringify([1, '2024/05'])); const c = $('input[data-field=recursive]'); c.checked = false; c.dispatchEvent(new Event('change', { bubbles: true })); fill($('.search-rule[data-op=offline] select:not([data-field=op])'), 'false'); return true;")
        b.click("$('button[type=submit]')")
        b.wait_route("/searches/:id")
        made = [x for x in mlog()[n0:] if x["path"] == "/searches" and x["method"] == "POST"]
        want = {"op": "all", "of": [{"op": "offline", "value": False}, {"op": "folder", "root": 1, "path": "2024/05", "recursive": False}]}
        check(len(made) == 1 and made[0]["body"]["query"] == want, f"saved {made}")
        summary = b.js("return norm($('.saved-search-summary').textContent);")
        check(summary == "File present and In folder “2024/05” of library folder 1", f"summary {summary!r}")
        # An unchosen folder is flagged instead of being sent.
        b.goto(s.url("/searches/new"))
        b.wait_route("/searches/new")
        b.js("fill($('input[name=name]'), 'x'); fill($('select[data-field=op]'), 'folder'); return true;")
        b.wait("$('select[data-field=folder]')", what="folder rule")
        n1 = len(mlog())
        b.click("$('button[type=submit]')")
        b.wait("$('.search-rule.invalid')", what="incomplete folder rule flagged")
        check(len(mlog()) == n1, "an incomplete folder rule was sent")
        return f"describe + round trip; builder saved {json.dumps(want, ensure_ascii=False)}"

    def search_origin():
        phone = {"op": "origin", "origin": "device", "device": 3}
        shot = {"op": "origin", "origin": "shotwell"}
        res = b.js("""const q = await import('/js/views/search/query.js'); const d = await import('/js/views/search/describe.js');
          const phone = %s, shot = %s;
          return { back: q.toAst(q.fromAst({ op: 'all', of: [phone, shot] })), phone: d.describe(phone), shot: d.describe(shot),
                   bad: q.validate(q.fromAst({ op: 'origin', origin: 'web', device: 3 })).length,
                   media: q.adhocToMedia(q.adhocFromQuery(new URLSearchParams('origin=web&origin_device=3'))),
                   ast: q.adhocToAst(q.adhocFromQuery(new URLSearchParams('origin_device=3'))),
                   url: q.adhocToSearch(q.adhocFromQuery(new URLSearchParams('origin=cli&junk=1'))) };""" % (json.dumps(phone), json.dumps(shot)))
        check(res["back"] == {"op": "all", "of": [phone, shot]}, f"round trip {res['back']}")
        check(res["phone"] == "Uploaded by phone #3" and res["shot"] == "Imported from: Shotwell", f"describe {res}")
        check(res["bad"] == 1, f"a device with origin web validated: {res['bad']}")
        check(res["media"] == {"origin": "device", "origin_device": 3}, f"ad-hoc → /media {res['media']}")
        check(res["ast"] == {"op": "all", "of": [phone]} and res["url"] == "?origin=cli", f"ad-hoc → AST / URL {res}")
        # The builder lists the phones from /media/origins, keeps the rule and saves a change.
        b.goto(s.url("/searches/new?" + urllib.parse.urlencode({"ast": json.dumps({"op": "all", "of": [phone]})})))
        b.wait_route("/searches/new")
        b.wait("$('select[data-field=origin]') && [...$('select[data-field=origin]').options].some((o) => o.value === 'device:3' && o.textContent.includes('Pixel 8'))", what="phones from /media/origins")
        state = b.js("const sel = $('select[data-field=origin]'); return { value: sel.value, opts: [...sel.options].map((o) => o.value) };")
        check(state["value"] == "device:3" and state["opts"][:6] == ["shotwell", "device", "web", "cli", "reconcile", "other"], f"builder {state}")
        n0 = len(mlog())
        b.js("fill($('input[name=name]'), 'Из браузера'); fill($('select[data-field=origin]'), 'web'); return true;")
        b.click("$('button[type=submit]')")
        b.wait_route("/searches/:id")
        made = [x for x in mlog()[n0:] if x["path"] == "/searches" and x["method"] == "POST"]
        want = {"op": "all", "of": [{"op": "origin", "origin": "web"}]}
        check(len(made) == 1 and made[0]["body"]["query"] == want, f"saved {made}")
        summary = b.js("return norm($('.saved-search-summary').textContent);")
        check(summary == "Imported from: browser upload", f"summary {summary!r}")
        # The ad-hoc chip names the phone; the results are read with the origin pair.
        b.goto(s.url("/searches?origin_device=3"))
        b.wait_route("/searches")
        b.wait("$('.adhoc-chip[data-filter=origin]') && $('.adhoc-chip[data-filter=origin]').textContent.includes('Pixel 8')", what="origin chip")
        b.wait("$('.search-results [data-testid=media-grid]') && $('.search-results [data-testid=media-grid]')._grid.source.filters.origin_device === 3", what="grid with the phone")
        b.click("$('.adhoc-chip[data-filter=origin] button')")
        b.wait("!new URLSearchParams(location.search).has('origin_device') && !$('.adhoc-chip[data-filter=origin]')", what="origin chip removed")
        return f"describe + round trip + ad-hoc; builder saved {json.dumps(want)}; chip"

    def duplicates_view():
        b.click("$('nav#nav a[data-nav=duplicates]')")
        b.wait_route("/duplicates")
        b.wait("$$('.dup-group').length >= 2 && $('.dup-compare tbody th')", what="groups with details")
        rows = b.js("return $$('.dup-group')[0].querySelectorAll('tbody tr').length;")
        b.click("$$('.dup-group')[1].querySelector('[data-action=keep]')")
        dialog_button(b, "Keep and trash the others")
        b.wait("!$$('.dup-group')[1].querySelector('.dup-resolved-note').hidden", what="group resolved")
        return f"{rows} compared facts per group; keep one → others trashed"

    # --- upload ---

    def upload_page():
        b.click("$('nav#nav a[data-nav=upload]')")
        b.wait_route("/upload")
        b.js("(await import('/mock/mock-8c.js')).reset8c(); return true;")
        # Batch options: a new event and a tag.
        b.click("$('[data-testid=upload-new-event]')")
        b.js("fill($('[data-testid=upload-new-event]'), 'Загрузка из теста'); return true;")
        b.js("fill($('.upload-options [data-testid=tag-input]'), 'Свеж'); return true;")
        b.wait("byText('.upload-options .tag-suggest-item', 'Create') || byText('.upload-options .tag-suggest-item', 'Свеж')", what="tag suggestion")
        b.js("$('.upload-options [data-testid=tag-input]').focus(); return true;")
        b.key("")
        b.wait("$$('.upload-options .tag-chip').length === 1", what="tag chip in options")
        files = """[
          new File(['mock: already in the library\\n'], 'known.jpg', { type: 'image/jpeg', lastModified: 1715938200000 }),
          new File(['mock: removed by a user\\n'], 'removed.jpg', { type: 'image/jpeg' }),
          new File([new Uint8Array(300000).fill(7)], 'new-photo.jpg', { type: 'image/jpeg' }),
          new File([new Uint8Array(120000).fill(9)], 'flaky-video.mp4', { type: 'video/mp4' }),
          new File([new Uint8Array(5000).fill(3)], 'unsupported.jpg', { type: 'image/jpeg' }),
          new File([new Uint8Array(7000).fill(4)], 'retry.jpg', { type: 'image/jpeg' }),
          new File([new Uint8Array(8000).fill(8)], 'lostfinish.jpg', { type: 'image/jpeg' }),
          new File(['plain text'], 'notes.txt', { type: 'text/plain' }),
          new File([new Uint8Array(300000).fill(7)], 'copy-of-new-photo.jpg', { type: 'image/jpeg' }),
        ]"""
        n = b.js(set_files_js("[data-testid=upload-files]", files))
        try:
            b.wait("$$('.upload-row').length === 9 && $$('.upload-row').every((r) => ['imported', 'known', 'duplicate', 'ignored', 'failed', 'skipped'].includes(r.dataset.status))", timeout=40, what="all settled")
        except Failure as e:
            summary = b.js("return norm($('.upload-summary').textContent);")
            raise Failure(f"{e}; rows {upload_rows(b)}; {summary}")
        rows = upload_rows(b)
        want = {"known.jpg": "known", "removed.jpg": "ignored", "new-photo.jpg": "imported", "flaky-video.mp4": "imported",
                "unsupported.jpg": "failed", "retry.jpg": "imported", "lostfinish.jpg": "imported", "notes.txt": "skipped",
                "copy-of-new-photo.jpg": "known"}
        check(rows == want, f"rows {rows}")
        ulog = b.js("return (await import('/mock/uploads.js')).uploadLog().map((x) => x.op);")
        check("patch-broken" in ulog and "head" in ulog, f"no HEAD recovery in {ulog}")
        b.wait("!$('[data-testid=upload-last-import]').hidden", what="last import link")
        b.wait("$('.upload-batch-notes .notice-success')", timeout=20, what="batch options applied")
        ev = [x for x in mlog() if x["method"] == "POST" and x["path"] == "/events"]
        check(ev and ev[-1]["body"]["name"] == "Загрузка из теста" and len(ev[-1]["body"]["media"]) == 4, f"batch event {ev}")
        texts = b.js("return $$('.upload-row').map((r) => norm(r.querySelector('.upload-status').textContent));")
        return f"{n} files: {texts}"

    def upload_pause_resume_cancel():
        files = """[new File([new Uint8Array(9 * 1024 * 1024 + 5).fill(1)], 'slow-1.mov', { type: 'video/quicktime' }),
                    new File([new Uint8Array(6 * 1024 * 1024).fill(2)], 'slow-2.mov', { type: 'video/quicktime' })]"""
        b.js(set_files_js("[data-testid=upload-files]", files))
        b.wait("byText('.upload-row', 'slow-1.mov') && byText('.upload-row', 'slow-1.mov').dataset.status === 'uploading'", timeout=30, what="slow-1 uploading")
        b.js("$$('.toast').forEach((x) => x.remove()); return true;")  # the "queued" toast covers the row buttons
        b.click("byText('.upload-row', 'slow-1.mov').querySelector('[data-action=pause]')")
        b.wait("byText('.upload-row', 'slow-1.mov').dataset.status === 'paused'", what="paused")
        b.wait("byText('.upload-row', 'slow-2.mov').querySelector('[data-action=cancel]')", what="slow-2 cancel button")
        b.js("byText('.upload-row', 'slow-2.mov').querySelector('[data-action=cancel]').click(); return true;")
        b.wait("byText('.upload-row', 'slow-2.mov').dataset.status === 'cancelled'", what="cancelled")
        b.click("byText('.upload-row', 'slow-1.mov').querySelector('[data-action=resume]')")
        b.wait("byText('.upload-row', 'slow-1.mov').dataset.status === 'imported'", timeout=40, what="resumed → imported")
        log = b.js("return (await import('/mock/uploads.js')).uploadLog();")
        created = [x for x in log if x["op"] == "create" and x.get("name") == "slow-2.mov"]
        if created:
            # A cancelled upload the server had started is discarded (DELETE /uploads/{id}).
            b.wait(f"(await import('/mock/uploads.js')).uploadLog().some((x) => x.op === 'discard' && x.id === {created[-1]['id']})", what="DELETE /uploads/{id} after cancel")
        ops = b.js("return (await import('/mock/uploads.js')).uploadLog().map((x) => x.op).slice(-12);")
        return f"pause → HEAD offset → resume → imported; cancel{' → discard' if created else ' (before any upload existed)'}; log tail {ops}"

    def global_drop():
        b.goto(s.url("/tags"))
        b.wait_route("/tags")
        b.js("""
          const dt = new DataTransfer();
          dt.items.add(new File([new Uint8Array(4000).fill(11)], 'dropped.png', { type: 'image/png' }));
          window.dispatchEvent(new DragEvent('dragenter', { bubbles: true, dataTransfer: dt }));
          return true;""")
        b.wait("!$('.drop-overlay').hidden", what="overlay shown")
        b.js("""
          const dt = new DataTransfer();
          dt.items.add(new File([new Uint8Array(4000).fill(11)], 'dropped.png', { type: 'image/png' }));
          document.body.dispatchEvent(new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer: dt }));
          return true;""")
        b.wait("byText('.toast', '1 file queued') && byText('.toast button', 'Show')", what="queued toast with Show")
        b.wait("$('[data-testid=upload-pill]') && !$('[data-testid=upload-pill]').hidden", what="floating status")
        b.click("byText('.toast button', 'Show')")
        b.wait_route("/upload")
        b.wait("byText('.upload-row', 'dropped.png') && byText('.upload-row', 'dropped.png').dataset.status === 'imported'", timeout=20, what="dropped file imported")
        return "drop anywhere → queued → floating status → imported"

    def upload_reload_resume():
        # A small file (bytes kept in IndexedDB) interrupted by a reload resumes by itself.
        b.js("$('[data-action=clear-finished]') && $('[data-action=clear-finished]').click(); return true;")
        files = "[new File([new Uint8Array(13 * 1024 * 1024).fill(5)], 'slow-reload.mov', { type: 'video/quicktime', lastModified: 1700000000000 })]"
        b.js(set_files_js("[data-testid=upload-files]", files))
        b.wait("byText('.upload-row', 'slow-reload.mov') && byText('.upload-row', 'slow-reload.mov').dataset.status === 'uploading' && (await import('/mock/uploads.js')).uploadLog().some((x) => x.op === 'patch')", timeout=30, what="first chunk sent")
        time.sleep(0.3)
        b.goto(s.url("/upload"))
        b.wait_route("/upload")
        b.wait("byText('.upload-row', 'slow-reload.mov')", timeout=20, what="restored after reload")
        b.wait("byText('.upload-row', 'slow-reload.mov').dataset.status === 'imported'", timeout=60, what="resumed after reload")
        ops = b.js("return (await import('/mock/uploads.js')).uploadLog().filter((x) => x.op !== 'check').map((x) => x.op + (x.offset !== undefined ? '@' + x.offset : ''));")
        check(any(o.startswith("head@") and not o.endswith("@0") for o in ops), f"no resume from a non-zero offset: {ops}")
        return f"ops {ops[-8:]}"

    def upload_needs_file():
        # A large file's bytes are not kept: after a reload it waits for the same file.
        b.js("""
          const p = await import('/js/views/upload/persist.js');
          const { session } = await import('/js/core/session.js');
          await p.putItem({ key: 'u-test-big', userId: session.get().user.id, name: 'big-video.mp4', size: 20000, lastModified: 1700000000001,
                            relPath: 'big-video.mp4', type: 'video/mp4', sha256: null, uploadId: null, token: null, batchId: 'b-none', addedAt: Date.now() });
          return true;""")
        b.goto(s.url("/upload"))
        b.wait_route("/upload")
        b.wait("byText('.upload-row', 'big-video.mp4') && byText('.upload-row', 'big-video.mp4').dataset.status === 'needs-file' && !$('.upload-needs-file').hidden", timeout=20, what="needs-file row + notice")
        b.js(set_files_js("[data-testid=upload-files]", "[new File([new Uint8Array(20000).fill(6)], 'big-video.mp4', { type: 'video/mp4', lastModified: 1700000000001 })]"))
        wait_toast(b, "1 interrupted upload continues")
        b.wait("byText('.upload-row', 'big-video.mp4').dataset.status === 'imported'", timeout=30, what="re-attached file imported")
        return "needs-file → same file chosen again → imported"

    def viewer_role():
        b.goto(s.url("/events?mock=viewer"))
        b.wait_route("/events")
        b.wait("$$('.event-card').length > 0", what="cards")
        check(not b.js("return !!$('.event-card-check');"), "viewer sees merge checkboxes")
        b.goto(s.url("/tags"))
        b.wait_route("/tags")
        check(not b.js("return !!$('[data-action=new-tag]') || !!$('.tag-menu');"), "viewer sees tag editing")
        b.goto(s.url("/upload"))
        b.wait_route("/forbidden")
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        return "no editing controls for viewers; /upload forbidden"

    def russian():
        b.js("localStorage.setItem('gallery.lang', 'ru'); return true;")
        out = []
        for path, pattern in (("/events", "/events"), ("/tags", "/tags"), ("/searches", "/searches"), ("/upload", "/upload"), ("/duplicates", "/duplicates"), ("/searches/new", "/searches/new")):
            b.goto(s.url(path))
            out.append(b.wait_route(pattern))
        b.js("localStorage.removeItem('gallery.lang'); return true;")
        return ", ".join(out)

    def phone():
        b.viewport(390, 844)
        try:
            for path in ("/events", "/tags", "/searches", "/upload", "/duplicates"):
                b.goto(s.url(path))
                b.wait_route(path)
                check(b.js("return document.documentElement.scrollWidth <= window.innerWidth + 1;"), f"{path}: horizontal overflow on a phone")
        finally:
            b.viewport(1280, 900)
        return "no horizontal overflow at 390 px"

    s.step("boot (mock admin)", boot)
    common_steps(s, b, real=False)
    s.step("events: grouped cover cards", events_list)
    s.step("events: name filter in the URL", events_filter)
    s.step("events: oldest / newest first (remembered)", events_order)
    s.step("events: multi-select merge", events_merge)
    s.step("event: inline rename + comment", event_detail_rename)
    s.step("event: 8c bulk actions in the bulk bar", bulk_actions_present)
    s.step("event: set cover + split here", bulk_cover_and_split)
    s.step("bulk: move to a new event", bulk_move_to_new_event)
    s.step("bulk: export as zip", export_dialog)
    s.step("drag the selection onto the sidebar's Events", drag_to_sidebar)
    s.step("viewer: tag chips + event slot", viewer_slots)
    s.step("events: No event bucket", no_event_bucket)
    s.step("event: delete", event_delete)
    s.step("tags: tree, keyboard, ё-aware filter", tags_tree)
    s.step("tags: create nested path", tags_create_nested)
    s.step("tags: drag to re-parent", tags_drag_reparent)
    s.step("tags: move dialog + rename", tags_move_dialog_and_rename)
    s.step("tags: merge", tags_merge)
    s.step("tags: delete subtree with counts", tags_delete_subtree)
    s.step("tag view: breadcrumb + grid", tag_detail)
    s.step("tag editor: tri-state, typeahead, create-on-enter", tag_editor_tristate)
    s.step("searches: saved list + sidebar", searches_page)
    s.step("search: ad-hoc bar ⇄ URL", adhoc_search)
    s.step("search: save as search via the builder", save_adhoc_and_builder)
    s.step("search: edit (none group) + delete", edit_and_delete_search)
    s.step("search: missing-file and folder criteria (describe, builder)", search_offline_folder)
    s.step("search: origin criterion (describe, ad-hoc, builder)", search_origin)
    s.step("duplicates: compare + keep", duplicates_view)
    s.step("upload: protocol outcomes + batch options", upload_page)
    s.step("upload: pause / resume / cancel", upload_pause_resume_cancel)
    s.step("upload: drop anywhere", global_drop)
    s.step("upload: survives a reload (bytes in IndexedDB)", upload_reload_resume)
    s.step("upload: re-attach a large file after a reload", upload_needs_file)
    s.step("viewer role gating", viewer_role)
    s.step("8c views in Russian", russian)
    s.step("phone layout", phone)


# ----------------------------------------------------------------------------- real server

JPEGS_JS = """(async () => {
  const out = [];
  const colours = ['#c0392b', '#27ae60', '#2980b9', '#8e44ad'];
  for (let i = 0; i < %(n)d; i++) {
    const c = new OffscreenCanvas(96 + i * 8, 64 + i * 4);
    const g = c.getContext('2d');
    g.fillStyle = colours[i %% colours.length]; g.fillRect(0, 0, c.width, c.height);
    g.fillStyle = '#fff'; g.font = '20px sans-serif'; g.fillText('8c-%(tag)s-' + i, 6, 30);
    const blob = await c.convertToBlob({ type: 'image/jpeg', quality: 0.9 });
    out.push(new File([blob], '%(tag)s-' + i + '.jpg', { type: 'image/jpeg', lastModified: Date.UTC(2024, 4, 17, 9, 30 + i) }));
  }
  return out;
})()"""


def real_steps(s, server):
    b = s.b
    st = {}

    def boot():
        # Real authentication (the dev stub's principal has no user row, so the
        # server cannot record uploads for it): first-run setup with a passkey.
        b.add_authenticator()
        b.goto(s.url("/"))
        b.wait_route("/setup")
        check(server.token, "no setup token printed:\n" + "\n".join(server.out[-20:]))
        b.js("const f = $('form[data-form=setup-begin]'); fill(f.setup_token, %s); fill(f.username, 'admin'); fill(f.display_name, 'Админ'); return true;" % json.dumps(server.token))
        b.click("$('form[data-form=setup-begin] button[type=submit]')")
        b.wait_route("/settings/security", timeout=30)
        b.goto(s.url("/"))
        b.wait_route("/")
        b.js("const p = await import('/js/views/upload/persist.js'); await p.clearAll(); return true;")
        out = []
        for path in ("/events", "/tags", "/searches", "/duplicates", "/upload", "/searches/new"):
            state, code = b.settle(s.url(path), path, tolerated=set())
            out.append(f"{path}:{state}")
        return " ".join(out)

    def upload_jpegs():
        b.goto(s.url("/upload"))
        b.wait_route("/upload")
        b.click("$('[data-testid=upload-new-event]')")
        b.js("fill($('[data-testid=upload-new-event]'), 'Загрузка 8c'); return true;")
        n = b.js(set_files_js("[data-testid=upload-files]", "await " + JPEGS_JS % {"n": 3, "tag": "real"}))
        b.wait("$$('.upload-row').length === 3 && $$('.upload-row').every((r) => ['imported', 'known', 'duplicate', 'ignored', 'failed', 'skipped'].includes(r.dataset.status))", timeout=90, what="uploads settled")
        rows = upload_rows(b)
        texts = b.js("return $$('.upload-row').map((r) => norm(r.querySelector('.upload-status').textContent));")
        st["upload_ok"] = all(v == "imported" for v in rows.values())
        check(st["upload_ok"], f"uploads: {rows} {texts}")
        b.wait("$('.upload-batch-notes li')", timeout=30, what="batch result")
        note = b.js("return norm($('.upload-batch-notes li').textContent);")
        st["media"] = b.js("const { uploads } = await import('/js/views/upload/engine.js'); return uploads.list().filter((x) => x.mediaId).map((x) => x.mediaId);")
        check(len(st["media"]) == 3, f"media ids {st['media']}")
        b.wait("!$('[data-testid=upload-last-import]').hidden", what="last import link")
        return f"{n} JPEGs imported (media {st['media']}); {note}"

    def upload_again_known():
        b.js("$('[data-action=clear-finished]').click(); return true;")
        b.js(set_files_js("[data-testid=upload-files]", "await " + JPEGS_JS % {"n": 1, "tag": "real"}))
        b.wait("$$('.upload-row').length === 1 && ['known', 'duplicate'].includes($('.upload-row').dataset.status)", timeout=60, what="recognised as known")
        return norm_status(b)

    big_jpeg = """(async () => {
      const c = new OffscreenCanvas(3600, 2700);
      const g = c.getContext('2d');
      const img = g.createImageData(c.width, c.height);
      for (let i = 0; i < img.data.length; i += 65536) crypto.getRandomValues(img.data.subarray(i, Math.min(img.data.length, i + 65536)));
      for (let i = 3; i < img.data.length; i += 4) img.data[i] = 255;
      g.putImageData(img, 0, 0);
      const blob = await c.convertToBlob({ type: 'image/jpeg', quality: 1 });
      return [new File([blob], '%s', { type: 'image/jpeg', lastModified: Date.UTC(2024, 5, 1) })];
    })()"""

    def pause_resume_real():
        b.js("$('[data-action=clear-finished]') && $('[data-action=clear-finished]').click(); return true;")
        # The first batch's "new event" became "add to that event"; these go by date.
        check(b.js("return $('input[name=upload-event][value=existing]').checked;"), "options did not switch to the created event")
        b.click("$('input[name=upload-event][value=none]')")
        b.js(set_files_js("[data-testid=upload-files]", "await " + big_jpeg % "noise-pause.jpg"))
        size = b.js("""const { uploads } = await import('/js/views/upload/engine.js');
          for (let i = 0; i < 3000; i++) {
            const it = uploads.list().find((x) => x.name === 'noise-pause.jpg');
            if (it && it.offset > 0 && it.offset < it.size) { uploads.pause(it.key); return [it.offset, it.size]; }
            if (it && ['imported', 'failed'].includes(it.status)) return ['finished-too-fast', it.size, it.status];
            await new Promise((r) => setTimeout(r, 5));
          }
          return null;""", timeout=120)
        check(size and size[0] != "finished-too-fast", f"could not pause mid-transfer: {size}")
        b.wait("byText('.upload-row', 'noise-pause.jpg').dataset.status === 'paused'", what="paused")
        b.js("$$('.toast').forEach((x) => x.remove()); return true;")
        b.click("byText('.upload-row', 'noise-pause.jpg').querySelector('[data-action=resume]')")
        b.wait("byText('.upload-row', 'noise-pause.jpg').dataset.status === 'imported'", timeout=90, what="resumed → imported")
        return f"paused at {size[0]} of {size[1]} bytes; HEAD → resumed → imported"

    def reload_resume_real():
        b.js("$('[data-action=clear-finished]').click(); return true;")
        b.js(set_files_js("[data-testid=upload-files]", "await " + big_jpeg % "noise-reload.jpg"))
        at = b.js("""const { uploads } = await import('/js/views/upload/engine.js');
          for (let i = 0; i < 3000; i++) {
            const it = uploads.list().find((x) => x.name === 'noise-reload.jpg');
            if (it && it.offset > 0 && it.offset < it.size) return [it.offset, it.size];
            if (it && ['imported', 'failed'].includes(it.status)) return ['finished-too-fast', it.status];
            await new Promise((r) => setTimeout(r, 5));
          }
          return null;""", timeout=120)
        check(at and at[0] != "finished-too-fast", f"could not reload mid-transfer: {at}")
        b.goto(s.url("/upload"))
        b.wait_route("/upload")
        b.wait("byText('.upload-row', 'noise-reload.jpg')", timeout=20, what="restored")
        b.wait("byText('.upload-row', 'noise-reload.jpg').dataset.status === 'imported'", timeout=120, what="resumed after reload → imported")
        return f"reloaded at {at[0]} of {at[1]} bytes; resumed from the server offset → imported"

    def last_import():
        b.click("$('[data-testid=upload-last-import]')")
        b.wait_route("/last-import")
        b.wait("$$('.media-tile').length >= 1", timeout=20, what="imported tiles")
        n = b.js("return $$('.media-tile').length;")
        return f"{n} tiles in the last import"

    def events_real():
        b.goto(s.url("/events"))
        b.wait_route("/events")
        b.wait("byText('.event-card', 'Загрузка 8c')", timeout=20, what="the batch's event card")
        b.click("byText('.event-card', 'Загрузка 8c').querySelector('a')")
        b.wait_route("/events/:id")
        b.wait("$$('.media-tile').length === 3", timeout=20, what="3 tiles")
        st["event"] = b.js("return Number(location.pathname.split('/').pop());")
        b.click("$('[data-action=rename-event]')")
        b.js("const i = $('.event-title-input'); i.value = 'Дача, июнь 2024'; return true;")
        b.key("")
        b.wait("norm($('h1.event-title').textContent) === 'Дача, июнь 2024'", what="renamed")
        # Split the last item (by capture order) into a new event via "Split here".
        b.js("const t = $$('.media-tile'); t[0].dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true, clientX: 1, clientY: 1 })); return true;")
        b.wait("!$('[data-testid=bulk-bar]').hidden", what="bulk bar")
        b.click("$('[data-testid=bulk-bar] [data-action=\"events.splitHere\"]')")
        b.wait("topDialog() && topDialog().querySelector('input[name=value]')", what="split prompt")
        b.js("fill(topDialog().querySelector('input[name=value]'), 'Вечер'); return true;")
        dialog_button(b, "Split")
        wait_toast(b, "New event with")
        b.wait("$$('.media-tile').length < 3", timeout=20, what="tiles left the event")
        left = b.js("return $$('.media-tile').length;")
        return f"event {st['event']} renamed; split here left {left} item(s)"

    def tags_real():
        from_ids = st["media"]
        b.js("(async () => { const { api } = await import('/js/core/api.js'); const { openTagEditor } = await import('/js/views/tags/editor.js'); openTagEditor({ api, ids: %s }); })(); return true;" % json.dumps(from_ids))
        b.wait("topDialog() && topDialog().querySelector('[data-testid=tag-input]')", what="tag editor")
        b.wait("!byText('dialog[open] [role=status]', 'Reading')", timeout=20, what="tags read")
        b.js("fill(topDialog().querySelector('[data-testid=tag-input]'), 'Места/Ёлкино'); return true;")
        b.wait("byText('dialog[open] .tag-suggest-item', 'Create')", what="create option")
        b.js("topDialog().querySelector('[data-testid=tag-input]').focus(); return true;")
        b.key("")
        b.wait("byText('dialog[open] .tag-editor-row', 'Места/Ёлкино')", what="row")
        b.click("$('[data-action=apply-tags]')")
        wait_toast(b, "Tags updated on 3 items")
        b.goto(s.url("/tags"))
        b.wait_route("/tags")
        b.js("fill($('[data-testid=tags-filter]'), 'елкино'); return true;")
        b.wait("byText('.tag-row .tag-name', 'Ёлкино')", what="ё-aware filter on real data")
        counts = b.js("return norm(byText('.tag-row', 'Ёлкино').querySelector('.tag-counts').textContent);")
        parent = b.js("return norm(byText('.tag-row', 'Места').querySelector('.tag-counts').textContent);")
        check(counts.startswith("3"), f"own count {counts!r}")
        st["tag"] = b.js("return Number(byText('.tag-row', 'Ёлкино').dataset.tagId);")
        b.click(f"$('.tag-row[data-tag-id=\"{st['tag']}\"] .tag-name')")
        b.wait_route("/tags/:id")
        b.wait("$$('.media-tile').length === 3", timeout=20, what="tag grid")
        return f"Места/Ёлкино created on Enter and attached: own {counts!r}, parent {parent!r}"

    def tags_rename_move_delete_real():
        b.goto(s.url("/tags"))
        b.wait_route("/tags")
        b.wait(f"$('.tag-row[data-tag-id=\"{st['tag']}\"]') || $$('.tag-row').length", what="rows")
        # The new tag is a child row: expand its parent when the row is not displayed.
        if not b.js(f"const r = $('.tag-row[data-tag-id=\"{st['tag']}\"]'); return !!r && r.getClientRects().length > 0;"):
            b.js("(byText('.tag-row', 'Места') || $('.tag-row')).focus(); return true;")
            b.key("")
        b.click(f"$('.tag-row[data-tag-id=\"{st['tag']}\"] .tag-menu')")
        b.click("byText('.menu button', 'Move to…')")
        b.click("topDialog().querySelector('[data-root]')")
        wait_toast(b, "Tag moved: Ёлкино")
        b.click("byText('.tag-row', 'Места').querySelector('.tag-menu')")
        b.click("byText('.menu button', 'Delete…')")
        b.wait("topDialog()", what="delete confirm")
        dialog_button(b, "Delete")
        wait_toast(b, "deleted")
        return "moved to top level; empty parent deleted"

    def saved_search_real():
        ast = {"op": "all", "of": [{"op": "tag", "tag": st["tag"], "descendants": True}, {"op": "kind", "kind": "photo"}]}
        b.goto(s.url("/searches/new?ast=" + json.dumps(ast)))
        b.wait_route("/searches/new")
        b.wait("$$('.search-rule').length === 2 && byText('.search-rule .tag-chip', 'Ёлкино')", what="builder with names")
        b.js("fill($('input[name=name]'), 'Ёлкино — фото'); return true;")
        b.click("$('button[type=submit]')")
        b.wait_route("/searches/:id")
        b.wait("$$('.media-tile').length === 3", timeout=20, what="saved search results")
        b.wait("byText('[data-testid=nav-searches] a', 'Ёлкино — фото')", what="sidebar entry")
        b.goto(s.url("/searches?q=real-0"))
        b.wait_route("/searches")
        b.wait("$('.search-results [data-testid=media-grid]')", what="ad-hoc results grid")
        return "saved search with tag + kind → 3 results; sidebar; ad-hoc q"

    def duplicates_real():
        b.goto(s.url("/duplicates"))
        b.wait_route("/duplicates")
        b.wait("$$('.dup-group').length || !$('.view-duplicates > p.muted:last-child').hidden", what="groups or the empty note")
        return b.js("return $$('.dup-group').length ? $$('.dup-group').length + ' groups' : 'empty: ' + norm($('.view-duplicates > p.muted:last-child').textContent);")

    def export_real():
        b.goto(s.url(f"/events/{st['event']}"))
        b.wait_route("/events/:id")
        b.wait("$$('.media-tile').length > 0", what="tiles")
        b.js("$('.media-tile').dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true, clientX: 1, clientY: 1 })); return true;")
        b.click("$('[data-testid=bulk-bar] [data-action=\"export.zip\"]')")
        ddir = pathlib.Path(smoke.FIREFOX_PREFS["browser.download.dir"])
        before = {p.name for p in ddir.glob("*.zip")}
        b.click("$('[data-action=export-go]')")
        b.wait("byText('.toast', 'The download has started')", 60, "export toast")
        # The browser streams the ticket URL to disk: wait for a complete new zip.
        deadline = time.time() + 60
        new = []
        while time.time() < deadline:
            new = [p for p in ddir.glob("*.zip") if p.name not in before and p.stat().st_size > 0 and not p.with_name(p.name + ".part").exists()]
            if new:
                break
            time.sleep(0.5)
        check(new, f"no zip downloaded into {ddir}: {sorted(x.name for x in ddir.iterdir())}")
        data = new[0].read_bytes()
        check(data[:2] == b"PK", f"{new[0].name} is not a zip ({data[:8]!r})")
        return f"ticket → {new[0].name} ({len(data)} bytes) streamed to disk"

    def delete_event_real():
        b.goto(s.url(f"/events/{st['event']}"))
        b.wait_route("/events/:id")
        b.click("$('[data-testid=event-menu]')")
        b.click("byText('.menu button', 'Delete event')")
        dialog_button(b, "Delete")
        b.wait_route("/events")
        return "deleted"

    s.step("boot + 8c routes settle (gallery serve)", boot)
    common_steps(s, b, real=True)
    s.step("upload: 3 JPEGs through the resumable protocol", upload_jpegs)
    s.step("upload: same content again → already in the library", upload_again_known)
    s.step("upload: pause mid-transfer, resume (HEAD offset)", pause_resume_real)
    s.step("upload: reload mid-transfer, resume from IndexedDB", reload_resume_real)
    s.step("last import link", last_import)
    s.step("event: batch event, rename, split here", events_real)
    s.step("tags: create path on Enter, attach, counts, tag grid", tags_real)
    s.step("tags: move + delete", tags_rename_move_delete_real)
    s.step("saved search: builder (names resolved) + results + sidebar", saved_search_real)
    s.step("duplicates view", duplicates_real)
    s.step("export as zip", export_real)
    s.step("event: delete", delete_event_real)


def norm_status(b):
    return b.js("return norm($('.upload-row .upload-status').textContent);")


# ----------------------------------------------------------------------------- main

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--suite", choices=["mock", "real", "all"], default="all")
    ap.add_argument("--gallery", default=str(smoke.ROOT / "target" / "debug" / "gallery"))
    ap.add_argument("--port", type=int, default=0, help="dev server port for the mock suite (default: a free one)")
    ap.add_argument("--workdir", help="directory for profiles and server state (default: a new temporary directory)")
    ap.add_argument("--keep", action="store_true", help="keep the work directory")
    ap.add_argument("--only", help="comma-separated substrings of step labels to run (debugging)")
    args = ap.parse_args()

    tool = smoke.missing_tool(args.suite)
    if tool:
        print(f"SKIP: {tool} not found")
        return 2
    smoke.FIREFOX_PREFS.update(EXTRA_PREFS)
    if args.only:
        # Debugging aid: run only steps whose label contains one of the given
        # substrings (plus the boot steps); later steps may depend on skipped ones.
        wanted = [w.strip() for w in args.only.split(",") if w.strip()]
        original = Suite.step

        def step(self, label, fn, *a, **kw):
            if label.startswith("boot") or any(w in label for w in wanted):
                return original(self, label, fn, *a, **kw)
            return None
        Suite.step = step
    if args.workdir:
        work = pathlib.Path(args.workdir)
        work.mkdir(parents=True, exist_ok=True)
        work = pathlib.Path(tempfile.mkdtemp(prefix="smoke-8c-", dir=work))
    else:
        work = pathlib.Path(tempfile.mkdtemp(prefix="smoke-8c-"))
    smoke.FIREFOX_PREFS["browser.download.dir"] = str(work / "downloads")
    suites, aborted = [], []

    def guarded(name, fn):
        try:
            fn()
        except Exception:
            aborted.append(name)
            print(f"  ABORTED {name}:\n{traceback.format_exc()}", flush=True)

    def run_mock():
        with contextlib.ExitStack() as stack:
            srv = devserver.make_server(args.port)
            threading.Thread(target=srv.serve_forever, daemon=True).start()
            stack.callback(srv.server_close)
            stack.callback(srv.shutdown)
            b = Browser(work)
            stack.callback(b.close)
            s = Suite("mock-8c", b, f"http://localhost:{srv.server_address[1]}")
            print(f"mock suite on port {srv.server_address[1]}", flush=True)
            mock_steps(s)
            suites.append(s)

    def run_real():
        if not pathlib.Path(args.gallery).exists():
            print(f"SKIP real suite: {args.gallery} missing (cargo build -p gallery-server)")
            return
        with contextlib.ExitStack() as stack:
            server = GalleryServer(args.gallery, work, stub=False)
            stack.callback(server.stop)
            b = Browser(work, ca_pem=server.ca)
            stack.callback(b.close)
            s = Suite("real-8c", b, server.origin)
            print(f"real suite against {server.origin} (real authentication, passkey setup)", flush=True)
            real_steps(s, server)
            suites.append(s)
        # After stop(): the pump thread has read everything, shutdown included.
        errs = [ln for ln in server.out if "ERROR" in ln or "panicked" in ln]
        if errs:
            print("server errors:\n  " + "\n  ".join(errs[-20:]))
        panics = [ln for ln in server.out if "panicked" in ln]
        if panics:
            s.results.append(("server did not panic", False, panics[0], 0))

    try:
        if args.suite in ("mock", "all"):
            guarded("mock-8c", run_mock)
        if args.suite in ("real", "all"):
            guarded("real-8c", run_real)
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
        else:
            print(f"kept {work}")

    total = sum(len(s.results) for s in suites)
    failed = [(s.name, r) for s in suites for r in s.failed]
    print(f"\n{total - len(failed)}/{total} steps passed")
    for name, (label, _, detail, _) in failed:
        print(f"  FAILED [{name}] {label}: {detail.splitlines()[0] if detail else ''}")
    for name in aborted:
        print(f"  ABORTED [{name}]")
    if not suites and not aborted:
        # The requested suite could not run (a missing gallery binary): not a pass.
        print("nothing ran")
        return 2
    return 1 if failed or aborted else 0


if __name__ == "__main__":
    sys.exit(main())
