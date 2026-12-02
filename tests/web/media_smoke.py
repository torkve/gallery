#!/usr/bin/env python3
"""Smoke tests of the media grid, timeline, selection and viewer (package 8b).

Reuses the harness of tests/web/smoke.py (headless Firefox over Marionette +
WebDriver BiDi; every step fails on console errors, CSP violations and missing
i18n keys).

Suites:
  mock  — tests/web/devserver.py + ?mock=1 (the generated library in web/mock/library.js),
          including 50 000 items for the virtualisation checks
  real  — `gallery serve` (debug build, dev stub auth) with JPEGs and a video imported
          through `gallery import`; derivative routes may answer 503
          (derivative_unavailable) until the media worker produces them — the UI
          must show placeholders, and nothing else is tolerated

    python3 tests/web/media_smoke.py [--suite mock|real|all] [--port N] [--workdir DIR]
                                     [--gallery target/debug/gallery] [--keep]

Ports are free ports chosen at run time unless --port is given (devserver only);
the Firefox profile lives in a fresh temporary directory (or under --workdir).
"""

import argparse
import contextlib
import datetime
import json
import pathlib
import shutil
import subprocess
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

GRID = "const G = () => $('[data-testid=media-grid]') && $('[data-testid=media-grid]')._grid;"
GX = "$('[data-testid=media-grid]')._grid"  # the grid, usable inside b.wait() expressions


def grid_ready(b, timeout=20):
    b.wait("$('[data-testid=media-grid]') && $('[data-testid=media-grid]').dataset.ready === 'true'", timeout, "media grid ready")


def first_visible(b):
    return b.js(GRID + """
      const top = document.querySelector('.topbar').getBoundingClientRect().bottom;
      const tiles = $$('.media-tile').filter((t) => { const r = t.getBoundingClientRect(); return r.bottom > top + 2 && r.top < innerHeight; });
      tiles.sort((a, b) => a.getBoundingClientRect().top - b.getBoundingClientRect().top || a.getBoundingClientRect().left - b.getBoundingClientRect().left);
      return tiles.length ? { id: Number(tiles[0].dataset.id), top: tiles[0].getBoundingClientRect().top } : null;""")


def click_tile(b, expr, **mods):
    """A synthetic click with modifiers (BiDi has no modifier+pointer chord helper)."""
    b.js("const el = (%s); el.scrollIntoView({ block: 'center' }); el.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, ctrlKey: %s, shiftKey: %s })); return true;"
         % (expr, "true" if mods.get("ctrl") else "false", "true" if mods.get("shift") else "false"))


def key_chord(b, *keys):
    """Presses keys together (modifiers first), e.g. key_chord(b, CTRL, 'a')."""
    down = [{"type": "keyDown", "value": k} for k in keys]
    up = [{"type": "keyUp", "value": k} for k in reversed(keys)]
    b.bidi.send("input.performActions", {"context": b.ctx, "actions": [{"type": "key", "id": "kbd2", "actions": down + up}]})


CTRL = "\ue009"
SHIFT = "\ue008"
ESC = "\ue00c"
RIGHT = "\ue014"
LEFT = "\ue012"
DOWN = "\ue015"
DELETE = "\ue017"
F2 = "\ue032"
F3 = "\ue033"
SPACE = " "


# ----------------------------------------------------------------------------- mock suite

def mock_suite(s: Suite):
    b = s.b
    st = {}

    def timeline_renders():
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        grid_ready(b)
        info = b.js(GRID + "return { tiles: $$('.media-tile').length, days: $$('.media-day').length, marks: $$('.scrubber-year').length, count: norm($('[data-testid=library-count]').textContent), total: G().source.total, segs: G().source.segments.length };")
        check(info["tiles"] > 10 and info["days"] > 0, f"grid {info}")
        check(info["marks"] > 0, "no scrubber year marks")
        check(info["total"] > 2000, f"total {info['total']}")
        st["total"] = info["total"]
        # Segments load their local days (local_from/local_to) — exactly the bucket counts.
        seg = b.js(GRID + """
          const segs = G().source.segments.filter((x) => !x.undated); const s = segs[Math.floor(segs.length / 2)];
          await G().loadSegment(s);
          const days = s.items.map((it) => it.taken_at.local.slice(0, 10));
          return { count: s.count, n: s.items.length, lo: s.dayLo, hi: s.dayHi, out: days.filter((d) => (s.dayLo && d < s.dayLo) || (s.dayHi && d >= s.dayHi)).length };""")
        check(seg["n"] == seg["count"] and seg["out"] == 0, f"segment {seg}")
        # The "No date" section: /media?undated=true.
        nd = b.js(GRID + """
          const s = G().source.segments.find((x) => x.undated); if (!s) return null;
          await G().loadSegment(s);
          return { count: s.count, n: s.items.length, dated: s.items.filter((it) => it.taken_at).length };""")
        check(nd and nd["n"] == nd["count"] and nd["n"] > 0 and nd["dated"] == 0, f"No date section {nd}")
        b.js(GRID + "const s = G().source.segments.find((x) => x.undated); G().scrollToId(s.items[0].id, { align: 'center' }); return true;")
        b.wait("$$('.media-day-label').some((x) => norm(x.textContent) === 'No date')", 15, "No date header")
        return f"{info['tiles']} tiles, {info['days']} day headers, {info['segs']} segments, '{info['count']}'; segment {seg['lo']}…{seg['hi']} = {seg['n']}; No date = {nd['n']}"

    def virtualisation_50k():
        b.goto(s.url("/?mock=1&mock_items=50000"))
        b.wait_route("/")
        grid_ready(b, 40)
        total = b.js(GRID + "return G().source.total;")
        check(total > 45000, f"total {total}")
        res = b.js(GRID + """
          const H = () => document.documentElement.scrollHeight;
          const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
          let maxNodes = 0, maxTiles = 0, maxInFlight = 0;
          const sample = () => {
            maxNodes = Math.max(maxNodes, document.getElementsByTagName('*').length);
            maxTiles = Math.max(maxTiles, document.querySelectorAll('.media-tile').length);
            maxInFlight = Math.max(maxInFlight, $('[data-testid=media-grid]')._loader.stats().inFlight);
          };
          // Fast random jumps, then a continuous fling.
          for (let k = 0; k < 40; k++) { window.scrollTo(0, (k * 0.6180339 % 1) * H()); await sleep(60); sample(); }
          for (let k = 0; k < 60; k++) { window.scrollBy(0, 1500); await sleep(16); sample(); }
          await sleep(1500); sample();
          return { maxNodes, maxTiles, maxInFlight, loaded: G().source.loadedCount(), stats: $('[data-testid=media-grid]')._loader.stats(), height: H() };""", timeout=120)
        check(res["maxNodes"] < 3000, f"DOM grew to {res['maxNodes']} nodes")
        check(res["maxTiles"] < 500, f"{res['maxTiles']} tiles rendered")
        check(res["loaded"] <= 8000, f"{res['loaded']} items held in memory")
        check(res["maxInFlight"] <= 12, f"{res['maxInFlight']} thumbnails in flight")
        st["big"] = True
        return f"{total} items, scroll height {res['height']} px, max {res['maxNodes']} DOM nodes / {res['maxTiles']} tiles, {res['loaded']} items in memory, thumbs {res['stats']}"

    def scrubber_jump():
        # Pointer drag on the scrubber to 70 %, then keyboard End / Home.
        sid = b.element("$('[data-testid=scrubber]')")
        b.bidi.send("input.performActions", {"context": b.ctx, "actions": [{
            "type": "pointer", "id": "mouse", "parameters": {"pointerType": "mouse"},
            "actions": [
                {"type": "pointerMove", "x": 0, "y": 0, "origin": {"type": "element", "element": {"sharedId": sid}}},
                {"type": "pointerDown", "button": 0},
                {"type": "pointerMove", "x": 0, "y": 150, "origin": {"type": "element", "element": {"sharedId": sid}}, "duration": 100},
                {"type": "pointerUp", "button": 0},
            ]}]})
        b.wait("$('.scrubber').getAttribute('aria-valuetext')", what="scrubber value")
        b.wait("$$('.media-tile').length > 0 && $$('.media-ph').every((p) => { const r = p.getBoundingClientRect(); return r.bottom < 60 || r.top > innerHeight; })", 20, "segment at the jump target loaded")
        label = b.js("return $('.scrubber').getAttribute('aria-valuetext');")
        y = b.js("return window.scrollY;")
        b.js("$('[data-testid=scrubber]').focus(); return true;")
        b.key("\ue010")  # End
        b.wait("window.scrollY > %d" % y, 10, "End jumped to the oldest month")
        b.wait("$$('.media-tile').length > 0 && $$('.media-ph').every((p) => { const r = p.getBoundingClientRect(); return r.bottom < 60 || r.top > innerHeight; })", 30, "oldest segment loaded")
        last = b.js("return $('.scrubber').getAttribute('aria-valuetext');")
        b.key("\ue011")  # Home
        b.wait("window.scrollY < 2000", 10, "Home jumped to the newest month")
        return f"drag → {label}; End → {last}; Home → top"

    def back_restores_position():
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        grid_ready(b)
        b.js("window.scrollTo(0, document.documentElement.scrollHeight * 0.4); return true;")
        time.sleep(1.5)
        before = first_visible(b)
        check(before, "no visible tile")
        b.js("$('a[href=\"/settings\"]').click(); return true;")
        b.wait_route("/settings")
        b.js("history.back(); return true;")
        b.wait_route("/")
        grid_ready(b)
        b.wait(f"(() => {{ const t = $('[data-id=\"{before['id']}\"]'); if (!t) return false; const r = t.getBoundingClientRect(); return Math.abs(r.top - {before['top']}) < 30; }})()", 15, f"tile {before['id']} back at y={before['top']:.0f}")
        return f"tile {before['id']} restored at y≈{before['top']:.0f}"

    def url_filters():
        out = []
        b.goto(s.url("/?kind=video"))
        b.wait_route("/")
        grid_ready(b)
        n = b.js("return $$('.media-tile').length;")
        check(n > 0 and b.js("return $$('.media-tile').every((t) => t.classList.contains('is-video'));"), "kind=video shows non-videos")
        check(b.js("return $('[data-testid=filter-kind]').value;") == "video", "kind select not in sync")
        out.append(f"kind=video {n}")
        b.js("fill($('[data-testid=filter-rating]'), '4'); return true;")
        b.wait("location.search.includes('rating=4') && document.documentElement.dataset.routeState === 'ready'", what="rating in URL")
        grid_ready(b)
        ok = b.js("return $$('.media-tile').length === 0 || $$('.media-tile').every((t) => (t.querySelector('.media-stars')?.textContent.length ?? 0) >= 4);")
        check(ok, "rating ≥ 4 shows lower ratings")
        out.append("rating=4")
        b.goto(s.url("/?sort=title&order=asc"))
        b.wait_route("/")
        grid_ready(b)
        check(b.js("return $$('.media-day').length === 0 && !$('[data-testid=scrubber]');"), "title sort is grouped")
        b.click("$('[data-testid=filter-order]')")
        b.wait("location.search.includes('order=desc') && document.documentElement.dataset.routeState === 'ready'", what="order toggled")
        out.append("sort=title asc→desc")
        b.goto(s.url("/?flagged=true"))
        b.wait_route("/")
        grid_ready(b)
        check(b.js("return $$('.media-tile').length > 0 && $$('.media-tile').every((t) => !!t.querySelector('.media-flag'));"), "flagged=true shows unflagged")
        out.append("flagged=true")
        return ", ".join(out)

    def mouse_selection():
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        grid_ready(b)
        click_tile(b, "$$('.media-tile')[1]", ctrl=True)
        click_tile(b, "$$('.media-tile')[4]", shift=True)
        b.wait("$$('.media-tile.selected').length === 4", what="ctrl + shift range of 4")
        check(b.js("return !$('[data-testid=bulk-bar]').hidden && norm($('.bulk-count').textContent);") == "4 selected", "bulk bar count")
        click_tile(b, "$$('.media-tile')[2]", ctrl=True)
        b.wait("$$('.media-tile.selected').length === 3", what="ctrl toggles off")
        # Select a whole day from its header.
        b.js("$$('.media-day-check')[1].click(); return true;")
        n_day = b.js("return $$('.media-day')[1]._ids.length;")
        b.wait(f"{GX}.selection.size >= {n_day}", what="day selected")
        b.key(ESC)
        b.wait("$$('.media-tile.selected').length === 0 && $('[data-testid=bulk-bar]').hidden", what="Escape clears")
        return f"range 4, toggle, day of {n_day}, Escape"

    def keyboard_navigation():
        b.js(GRID + "G().selection.clear(); return true;")
        b.js("const t = $$('.media-tile')[0]; t.focus(); return true;")
        first = b.js("return Number(document.activeElement.dataset.id);")
        b.key(RIGHT)
        b.wait(f"Number(document.activeElement.dataset.id) !== {first}", what="ArrowRight moved focus")
        second = b.js("return Number(document.activeElement.dataset.id);")
        b.key(DOWN)
        b.wait(f"Number(document.activeElement.dataset.id) !== {second}", what="ArrowDown moved focus")
        b.key(SPACE)
        b.wait("$$('.media-tile.selected').length === 1", what="Space selects")
        key_chord(b, SHIFT, RIGHT)
        b.wait("$$('.media-tile.selected').length === 2", what="Shift+Right extends")
        key_chord(b, CTRL, "a")
        b.wait("$('[data-testid=media-grid]')._grid.selection.size === $('[data-testid=media-grid]')._grid.source.total", 20, "Ctrl+A selects the whole listing")
        n = b.js(GRID + "return G().selection.size;")
        b.key(ESC)
        b.wait("$('[data-testid=media-grid]')._grid.selection.size === 0", what="cleared")
        return f"arrows, Space, Shift+Right, Ctrl+A = {n}"

    def rating_flag_trash_keys():
        b.js(GRID + "G().selection.clear(); return true;")
        b.js("const t = $$('.media-tile')[3]; t.focus(); return true;")
        tid = b.js("return Number(document.activeElement.dataset.id);")
        b.key("3")
        b.wait(f"$('[data-id=\"{tid}\"] .media-stars') && $('[data-id=\"{tid}\"] .media-stars').textContent === '★★★'", what="key 3 rates")
        flagged = b.js(f"return !!$('[data-id=\"{tid}\"] .media-flag');")
        key_chord(b, CTRL, "g")
        b.wait(f"!!$('[data-id=\"{tid}\"] .media-flag') === {str(not flagged).lower()}", what="Ctrl+G toggles the flag")
        # Bulk menu: rate 5 for a selection.
        click_tile(b, "$$('.media-tile')[0]", ctrl=True)
        click_tile(b, "$$('.media-tile')[1]", ctrl=True)
        b.click("$('[data-action=\"media.rate\"]')")
        b.wait("$('.menu [role=menuitem]')", what="rating menu")
        b.click("byText('.menu [role=menuitem]', '5 stars')")
        b.wait("$$('.media-tile.selected .media-stars').filter((x) => x.textContent === '★★★★★').length === 2", what="bulk 5 stars")
        b.key(ESC)
        # Delete moves the focused item to the trash; Undo brings it back.
        b.js(f"$('[data-id=\"{tid}\"]').focus(); return true;")
        b.key(DELETE)
        b.wait(f"!$('[data-id=\"{tid}\"]')", what="Delete trashed the item")
        b.click("byText('.toast button', 'Undo')")
        b.wait(f"!!$('[data-id=\"{tid}\"]')", 15, "Undo restored the item")
        return f"item {tid}: 3★, flag, trash + undo; bulk 5★"

    def fresh_timeline():
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        grid_ready(b)
        b.js(GRID + "G().selection.clear(); return true;")

    def tile_ids(n):
        return b.js(f"return $$('.media-tile:not(.is-video)').slice(0, {n}).map((t) => Number(t.dataset.id));")

    def select(ids):
        b.js(GRID + "G().selection.clear(); return true;")
        for i in ids:
            click_tile(b, f"$('[data-id=\"{i}\"]')", ctrl=True)
        b.wait(f"{GX}.selection.size === {len(ids)} && !$('[data-testid=bulk-bar]').hidden", what=f"{len(ids)} selected")

    def ratings(ids):
        return b.js(GRID + f"return {json.dumps(ids)}.map((id) => G().source.item(id)?.rating);")

    def log_len():
        return b.js("return (await import('/mock/library.js')).requestLog().length;")

    def log_since(n):
        return b.js(f"return (await import('/mock/library.js')).requestLog().slice({n});")

    def bulk_ops(entries, op):
        return [e["body"] for e in entries if e["method"] == "POST" and e["path"] == "/media/bulk" and (e["body"] or {}).get("op") == op]

    def rating_step_keys():
        fresh_timeline()
        ids = tile_ids(3)
        # 5★, rejected, 2★ — then > / < move each from its own rating.
        for i, k in zip(ids, ("5", "9", "2")):
            b.js(GRID + f"G().selection.clear(); $('[data-id=\"{i}\"]').focus(); return true;")
            b.key(k)
        b.wait(f"JSON.stringify({json.dumps(ids)}.map((id) => {GX}.source.item(id)?.rating)) === '[5,-1,2]'", what="ratings set with 5 / 9 / 2")
        select(ids)
        n0 = log_len()
        b.key(">")
        b.wait(f"JSON.stringify({json.dumps(ids)}.map((id) => {GX}.source.item(id)?.rating)) === '[5,0,3]'", what="> raised each by one (5 clamped)")
        ops = bulk_ops(log_since(n0), "set_rating")
        check(sorted((o["args"]["rating"], sorted(o["media"])) for o in ops) == sorted([(0, [ids[1]]), (3, [ids[2]])]),
              f"> sent {ops}")
        check(not [e for e in log_since(n0) if e["method"] == "PATCH"], "> must use the bulk set_rating op")
        b.key("<")
        b.wait(f"JSON.stringify({json.dumps(ids)}.map((id) => {GX}.source.item(id)?.rating)) === '[4,-1,2]'", what="< lowered each by one")
        b.key("<")
        b.wait(f"JSON.stringify({json.dumps(ids)}.map((id) => {GX}.source.item(id)?.rating)) === '[3,-1,1]'", what="< again (rejected clamped)")
        # The bulk bar's rating menu offers the same.
        b.click("$('[data-action=\"media.rate\"]')")
        b.wait("byText('.menu [role=menuitem]', 'Increase rating')", what="Increase rating in the menu")
        b.click("byText('.menu [role=menuitem]', 'Increase rating')")
        b.wait(f"JSON.stringify({json.dumps(ids)}.map((id) => {GX}.source.item(id)?.rating)) === '[4,0,2]'", what="menu increase")
        b.click("$('[data-action=\"media.rate\"]')")
        b.wait("byText('.menu [role=menuitem]', 'Decrease rating')", what="Decrease rating in the menu")
        b.click("byText('.menu [role=menuitem]', 'Decrease rating')")
        b.wait(f"JSON.stringify({json.dumps(ids)}.map((id) => {GX}.source.item(id)?.rating)) === '[3,-1,1]'", what="menu decrease")
        # Two quick presses: two steps, each from the previous result.
        b.key(">")
        b.key(">")
        b.wait(f"JSON.stringify({json.dumps(ids)}.map((id) => {GX}.source.item(id)?.rating)) === '[5,1,3]'", what="> > in quick succession")
        # Selected items that are not loaded: their rating is read first.
        far = b.js(GRID + """
          const segs = G().source.segments.filter((x) => !x.undated); const s = segs[segs.length - 1];
          await G().loadSegment(s); const it = s.items.find((x) => x.rating >= 0 && x.rating < 5);
          return it ? { id: it.id, rating: it.rating } : null;""")
        check(far, "no item to rate in the last segment")
        r = b.js(f"""const a = await import('/js/media/actions.js'); const m = await import('/js/core/api.js');
          await a.adjustRating(m.api, [{far['id']}], 1, () => undefined);
          return (await m.api.get('/media/{far['id']}')).rating;""")
        check(r == far["rating"] + 1, f"unloaded item {far}: rating {r}")
        # Many unloaded items: ratings come from listing pages, not one GET per item.
        many = b.js(GRID + """
          const a = await import('/js/media/actions.js'); const m = await import('/js/core/api.js');
          const { ids } = await G().source.allIds(600);
          // Every rating of the listing (the mock pages by at most 500: follow the cursor).
          const all = async () => {
            const out = new Map();
            let cursor;
            do {
              const page = await m.api.get('/media', { query: { ...G().source.filters, limit: 500, cursor } });
              for (const it of page.items) out.set(it.id, it.rating);
              cursor = page.next;
            } while (cursor);
            return out;
          };
          const before = await all();
          const gets = [];
          const api = { get: (p, o) => { gets.push(p); return m.api.get(p, o); }, post: (p, b) => m.api.post(p, b) };
          await a.adjustRating(api, ids, -1, () => undefined, (p) => p, G().source.filters);
          const after = await all();
          const bad = ids.filter((id) => !before.has(id) || after.get(id) !== Math.max(-1, before.get(id) - 1));
          return { n: ids.length, gets: gets.length, single: gets.filter((p) => /^\\/media\\/\\d+$/.test(p)).length, bad: bad.length, checked: ids.filter((id) => before.has(id) && after.has(id)).length };""")
        check(many["n"] == 600 and many["single"] == 0 and many["gets"] <= 10 and many["bad"] == 0 and many["checked"] == 600, f"600 unloaded items: {many}")
        b.key(ESC)
        return f"{ids}: 5/−1/2 → > → 5/0/3 → < → 4/−1/2 → < → 3/−1/1; menu ±1; > > → 5/1/3; unloaded item {far['rating']}→{r}; 600 unloaded: {many['gets']} listing GETs"

    def bulk_edit_ops():
        fresh_timeline()
        ids = tile_ids(2)
        select(ids)
        n0 = log_len()
        b.click("$('[data-action=\"editor.flipH\"]')")
        b.wait(f"(await import('/mock/library.js')).requestLog().slice({n0}).some((e) => e.body && e.body.op === 'flip' && e.body.args.axis === 'horizontal')", what="flip horizontal sent")
        b.click("$('[data-action=\"editor.flipV\"]')")
        b.wait(f"(await import('/mock/library.js')).requestLog().slice({n0}).some((e) => e.body && e.body.op === 'flip' && e.body.args.axis === 'vertical')", what="flip vertical sent")
        flips = bulk_ops(log_since(n0), "flip")
        check(len(flips) == 2 and all(sorted(f["media"]) == sorted(ids) for f in flips), f"flips {flips}")
        # Revert asks first; Cancel sends nothing.
        b.click("$('[data-action=\"editor.revert\"]')")
        b.wait("topDialog() && byText('dialog[open] h2', 'Revert 2 items to the original?')", what="revert confirmation")
        b.click("byText('dialog[open] button', 'Cancel')")
        b.wait("!topDialog()", what="revert cancelled")
        check(not bulk_ops(log_since(n0), "revert_edits"), "cancelled revert was sent")
        b.wait(f"{GX}.selection.size === 2", what="selection kept")
        b.click("$('[data-action=\"editor.revert\"]')")
        b.wait("topDialog()", what="revert confirmation again")
        b.click("byText('dialog[open] button.primary', 'Revert to original')")
        b.wait("byText('.toast', 'reverted to the original')", what="revert done")
        rev = bulk_ops(log_since(n0), "revert_edits")
        check(len(rev) == 1 and sorted(rev[0]["media"]) == sorted(ids) and "args" not in rev[0], f"revert {rev}")
        # One title for all selected.
        b.wait(f"{GX}.selection.size === 2", what="selection kept after revert")
        b.click("$('[data-action=\"media.title\"]')")
        b.wait("topDialog() && topDialog().querySelector('input[name=value]')", what="title dialog")
        b.js("fill(topDialog().querySelector('input[name=value]'), '  Bulk title '); return true;")
        b.click("byText('dialog[open] button.primary', 'Save')")
        b.wait(f"{json.dumps(ids)}.every((id) => {GX}.source.item(id)?.title === 'Bulk title')", what="titles patched")
        # One comment for all selected (F3 opens the same dialog).
        b.key(F3)
        b.wait("topDialog() && topDialog().querySelector('textarea[name=value]')", what="comment dialog from F3")
        b.js("fill(topDialog().querySelector('textarea[name=value]'), 'Bulk comment'); return true;")
        b.click("byText('dialog[open] button.primary', 'Save')")
        b.wait("!topDialog()", what="comment dialog closed")
        b.wait(f"(await import('/mock/library.js')).requestLog().slice({n0}).some((e) => e.body && e.body.op === 'set_comment')", what="set_comment sent")
        comments = b.js(f"const m = await import('/js/core/api.js'); return Promise.all({json.dumps(ids)}.map(async (id) => (await m.api.get('/media/' + id)).comment));")
        check(comments == ["Bulk comment", "Bulk comment"], f"comments {comments}")
        # F2: title dialog prefilled with the shared title; an empty title clears it.
        b.key(F2)
        b.wait("topDialog() && topDialog().querySelector('input[name=value]') && topDialog().querySelector('input[name=value]').value === 'Bulk title'", what="F2 title dialog, prefilled")
        b.js("fill(topDialog().querySelector('input[name=value]'), ''); return true;")
        b.click("byText('dialog[open] button.primary', 'Save')")
        b.wait(f"{json.dumps(ids)}.every((id) => {GX}.source.item(id)?.title === null)", what="titles cleared")
        titles = bulk_ops(log_since(n0), "set_title")
        check([t["args"]["title"] for t in titles] == ["Bulk title", None], f"set_title {titles}")
        b.key(ESC)
        return f"{ids}: flip H + V, revert (cancel, confirm), title, comment (F3), F2 clears the title"

    def bulk_duplicate_remove():
        fresh_timeline()
        total = b.js(GRID + "return G().source.total;")
        ids = tile_ids(4)
        select(ids[:2])
        n0 = log_len()
        b.click("$('[data-action=\"media.duplicate\"]')")
        b.wait("byText('.toast', '2 copies created')", what="duplicate toast")
        b.wait(f"{GX}.source.total === {total + 2}", 15, "two copies in the timeline")
        dups = [e["path"] for e in log_since(n0) if e["path"].endswith("/duplicate")]
        check(sorted(dups) == sorted(f"/media/{i}/duplicate" for i in ids[:2]), f"duplicate requests {dups}")
        # Remove from library: the dialog says the files stay; Cancel keeps everything.
        select(ids[2:4])
        b.click("$('[data-action=\"media.remove\"]')")
        b.wait("topDialog() && topDialog().querySelector('[data-testid=remove-dialog]')", what="remove dialog")
        text = b.js("return norm(topDialog().textContent);")
        check("Their files stay on disk" in text and "Trash files" in text and "Remove from library" in text, f"remove dialog: {text}")
        b.click("byText('dialog[open] button', 'Cancel')")
        b.wait("!topDialog()")
        check(not [e for e in log_since(n0) if e["path"] == "/media/remove"], "cancelled remove was sent")
        b.click("$('[data-action=\"media.remove\"]')")
        b.wait("topDialog() && topDialog().querySelector('[data-testid=remove-dialog]')", what="remove dialog again")
        b.click("byText('dialog[open] button.primary', 'Remove from library')")
        b.wait(f"!$('[data-id=\"{ids[2]}\"]') && !$('[data-id=\"{ids[3]}\"]')", what="removed tiles left the grid")
        b.wait("byText('.toast', 'removed from the library (files kept)')", what="remove toast")
        rm = [e["body"] for e in log_since(n0) if e["path"] == "/media/remove"]
        check(rm == [{"media": ids[2:4], "delete_files": False}], f"remove request {rm}")
        # Shift+Delete on the focused item, "Trash files".
        b.wait(f"{GX}.selection.size === 0", what="selection emptied")
        b.js(f"$('[data-id=\"{ids[0]}\"]').focus(); return true;")
        key_chord(b, SHIFT, DELETE)
        b.wait("topDialog() && byText('dialog[open] h2', 'Remove 1 item from the library?')", what="Shift+Delete asks")
        b.click("byText('dialog[open] button', 'Trash files')")
        b.wait(f"!$('[data-id=\"{ids[0]}\"]')", what="trashed-files item left the grid")
        rm = [e["body"] for e in log_since(n0) if e["path"] == "/media/remove"]
        check(rm[-1] == {"media": [ids[0]], "delete_files": True}, f"remove request {rm[-1]}")
        # Ctrl+D duplicates the focused item.
        before = b.js(GRID + "return G().source.total;")
        b.js(f"$('[data-id=\"{ids[1]}\"]').focus(); return true;")
        key_chord(b, CTRL, "d")
        b.wait(f"{GX}.source.total === {before + 1}", 15, "Ctrl+D duplicated")
        return f"duplicate {ids[:2]} (+2), remove {ids[2:4]} keeping files, Shift+Delete {ids[0]} trashing files, Ctrl+D {ids[1]}"

    def viewer_new_actions():
        fresh_timeline()
        total = b.js(GRID + "return G().source.total;")
        first = tile_ids(1)[0]
        b.click(f"$('[data-id=\"{first}\"]')")
        b.wait(f"$('[data-testid=viewer]') && $('[data-testid=viewer]').dataset.id === '{first}' && $('[data-testid=viewer-info] dl') && $('.viewer-tools [data-action=remove]')", what="viewer with remove")
        stars = "$$('.viewer-info .star.on').length"
        n0 = log_len()
        b.key("5")
        b.wait(f"{stars} === 5", what="5 stars")
        n1 = log_len()
        b.key(">")
        time.sleep(0.5)
        check(log_len() == n1, "> at 5 stars must not send anything")
        b.key("<")
        b.wait(f"{stars} === 4", what="< → 4 stars")
        b.key("<")
        b.key("<")
        b.wait(f"{stars} === 2", what="< < in quick succession → 2 stars")
        b.key("9")
        b.wait("$('.viewer-info .badge-danger')", what="rejected")
        n2 = log_len()
        b.key("<")
        time.sleep(0.5)
        check(log_len() == n2, "< when rejected must not send anything")
        b.key(">")
        b.wait(f"!$('.viewer-info .badge-danger') && {stars} === 0", what="> → unrated")
        pat = [e["body"]["rating"] for e in log_since(n0) if e["method"] == "PATCH" and "rating" in (e["body"] or {})]
        check(pat == [5, 4, 3, 2, -1, 0], f"viewer ratings {pat}")
        # Duplicate: toolbar button and Ctrl+D.
        b.click("$('.viewer-tools [data-action=duplicate]')")
        b.wait("byText('.toast', '1 copy created')", what="viewer duplicate")
        b.wait(f"{GX}.source.total === {total + 1}", 15, "copy in the timeline")
        key_chord(b, CTRL, "d")
        b.wait(f"{GX}.source.total === {total + 2}", 15, "Ctrl+D in the viewer")
        dups = [e["path"] for e in log_since(n0) if e["path"].endswith("/duplicate")]
        check(dups == [f"/media/{first}/duplicate"] * 2, f"duplicates {dups}")
        check(b.js("return $('[data-testid=viewer]').dataset.id;") == str(first), "the viewer left the original")
        # Remove from library: Cancel, then remove (keep files) → the viewer moves on.
        b.click("$('.viewer-tools [data-action=remove]')")
        b.wait("topDialog() && topDialog().querySelector('[data-testid=remove-dialog]')", what="viewer remove dialog")
        check("Its file stays on disk" in b.js("return norm(topDialog().textContent);"), "dialog does not say the file stays")
        b.key(ESC)
        b.wait("!topDialog()", what="dialog dismissed")
        check(b.js("return $('[data-testid=viewer]').dataset.id;") == str(first), "dismissed dialog removed the item")
        b.click("$('.viewer-tools [data-action=remove]')")
        b.wait("topDialog()")
        b.click("byText('dialog[open] button.primary', 'Remove from library')")
        b.wait(f"$('[data-testid=viewer]') && !$('[data-testid=viewer]').hidden && $('[data-testid=viewer]').dataset.id !== '{first}' && $('[data-testid=viewer]').dataset.id", 15, "viewer moved to a neighbour")
        nxt = int(b.js("return $('[data-testid=viewer]').dataset.id;"))
        check(not b.js(f"return !!{GX}.source.item({first});"), "removed item still in the listing")
        # Shift+Delete in the viewer, "Trash files".
        b.wait(f"$('[data-testid=viewer-info] dl') && $('[data-testid=viewer]').dataset.id === '{nxt}'")
        key_chord(b, SHIFT, DELETE)
        b.wait("topDialog() && topDialog().querySelector('[data-testid=remove-dialog]')", what="Shift+Delete in the viewer")
        b.click("byText('dialog[open] button', 'Trash files')")
        b.wait(f"$('[data-testid=viewer]').dataset.id !== '{nxt}'", 15, "viewer moved on again")
        rm = [e["body"] for e in log_since(n0) if e["path"] == "/media/remove"]
        check(rm == [{"media": [first], "delete_files": False}, {"media": [nxt], "delete_files": True}], f"remove requests {rm}")
        b.key(ESC)
        b.wait("!location.search.includes('view=')", what="closed")
        return f"{first}: 5 → > (no-op) → 4 → < < → 2, reject → < (no-op) → > 0; duplicate ×2; remove keeps files; {nxt}: Shift+Delete trashes files"

    def hosted_viewer_no_list_actions():
        # Viewers without a grid (createViewerHost: duplicates, upload, face clusters)
        # offer no Remove from library / Duplicate: their page could not show the result.
        b.goto(s.url("/duplicates?mock=1"))
        b.wait_route("/duplicates")
        b.wait("$('a[href=\"/duplicates?view=100010\"]')", 15, "duplicate group 100010…100012")
        b.js("$('a[href=\"/duplicates?view=100010\"]').click(); return true;")
        b.wait("$('[data-testid=viewer]') && $('[data-testid=viewer]').dataset.id === '100010' && $('[data-testid=viewer-info] dl') && $('.viewer-tools [data-action=trash]')", 15, "hosted viewer on 100010")
        tools = b.js("return $$('.viewer-tools [data-action]').map((x) => x.dataset.action);")
        check("remove" not in tools and "duplicate" not in tools and "trash" in tools, f"hosted viewer toolbar {tools}")
        n0 = log_len()
        key_chord(b, SHIFT, DELETE)
        key_chord(b, CTRL, "d")
        time.sleep(0.7)
        check(not topDialog_open(), "Shift+Delete opened a dialog in a hosted viewer")
        check(log_len() == n0, f"a hosted viewer sent {log_since(n0)}")
        check(b.js("return $('[data-testid=viewer]').dataset.id;") == "100010", "the hosted viewer moved")
        b.key(RIGHT)
        b.wait("new URLSearchParams(location.search).get('view') === '100011'", what="→ to 100011")
        b.key(ESC)
        b.wait("!location.search.includes('view=')", what="closed")
        check(b.js("return !!$('.dup-item[data-media-id=\"100010\"]');"), "the duplicates page lost 100010")
        return f"toolbar {tools}; Shift+Delete / Ctrl+D do nothing"

    def calls_since(n):
        return b.js(f"return (await import('/mock/mock.js')).callLog().slice({n});")

    def calls_len():
        return b.js("return (await import('/mock/mock.js')).callLog().length;")

    def editor_no_hiding():
        # Hidden items exist only for administrators: an editor has no Ctrl+H and no
        # Hide action; the admin has the action.
        b.goto(s.url("/?mock=editor"))
        b.wait_route("/")
        grid_ready(b)
        nav = b.js("return $$('nav#nav a[data-nav]').map((a) => a.dataset.nav);")
        check("upload" in nav and "admin" not in nav, f"not an editor's sidebar: {nav}")
        tid = tile_ids(1)[0]
        b.js(GRID + f"G().selection.clear(); $('[data-id=\"{tid}\"]').focus(); return true;")
        # Positive control: Ctrl+G (flag) reaches the grid and is sent.
        before = b.js(GRID + f"return !!G().source.item({tid})?.flagged;")
        n0 = calls_len()
        key_chord(b, CTRL, "g")
        b.wait(f"{GX}.source.item({tid})?.flagged === {'false' if before else 'true'}", what="Ctrl+G flagged the tile")
        sent = [c for c in calls_since(n0) if c["path"] == "/media/bulk" and (c["body"] or {}).get("op") == "set_flagged"]
        check(sent and sent[0]["body"]["media"] == [tid], f"Ctrl+G sent {calls_since(n0)}")
        # Ctrl+H: nothing is sent, the tile stays, no toast.
        b.js(GRID + f"G().selection.clear(); $('[data-id=\"{tid}\"]').focus(); return true;")
        toasts = b.js("return $$('.toast').length;")
        n1 = calls_len()
        key_chord(b, CTRL, "h")
        time.sleep(0.8)
        tried = [c for c in calls_since(n1)
                 if (c["body"] or {}).get("op") == "set_hidden" or "hidden" in (c["body"] or {})]
        check(not tried, f"Ctrl+H as an editor sent {tried}")
        check(b.js(f"return !!$('[data-id=\"{tid}\"]');"), "the tile left the grid after Ctrl+H")
        check(b.js("return $$('.toast').length;") <= toasts, "Ctrl+H showed a toast")
        # The bulk bar as rendered: editor actions shown, Hide not.
        click_tile(b, f"$('[data-id=\"{tid}\"]')", ctrl=True)
        b.wait("!$('[data-testid=bulk-bar]').hidden", what="bulk bar")
        shown = b.js("return $$('[data-testid=bulk-bar] [data-action]').map((x) => x.dataset.action);")
        check("media.title" in shown and "media.trash" in shown, f"editor bulk bar lacks editor actions: {shown}")
        check("media.hide" not in shown, f"editor bulk bar offers Hide: {shown}")
        b.key(ESC)
        # Export tickets are issued for any ids and resolved when redeemed: a hidden id
        # and an absent one fail alike for an editor — also behind a visible one, so every
        # id of a ticket is checked — and a ticket of visible items streams.
        visible2 = tile_ids(2)[1]
        redeemed = b.js(f"""
          const lib = await import('/mock/library.js');
          const {{ api, apiUrl }} = await import('/js/core/api.js');
          const hidden = lib.hiddenIds()[0];
          const out = {{}};
          for (const [k, ids] of [
            ['hidden', [hidden]], ['absent', [99999999]],
            ['visible+hidden', [{tid}, hidden]], ['visible+absent', [{tid}, 99999999]],
            ['visible', [{tid}, {visible2}]],
          ]) {{
            const t = await api.post('/export/tickets', {{ media: ids, options: {{ variant: 'original' }} }});
            out[k] = apiUrl(t.url.slice('/api/v1'.length));
          }}
          return out;""")
        refused = {k: v for k, v in redeemed.items() if k != "visible"}
        check(set(refused.values()) == {"/mock/export-refused"} and redeemed["visible"] == "/mock/placeholder.svg",
              f"ticket redemption: {redeemed}")
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        grid_ready(b)
        tid = tile_ids(1)[0]
        b.js(GRID + "G().selection.clear(); return true;")
        click_tile(b, f"$('[data-id=\"{tid}\"]')", ctrl=True)
        b.wait("!$('[data-testid=bulk-bar]').hidden", what="admin bulk bar")
        admin = b.js("return $$('[data-testid=bulk-bar] [data-action]').map((x) => x.dataset.action);")
        check("media.hide" in admin, f"admin bulk bar lacks Hide: {admin}")
        b.key(ESC)
        return f"editor: Ctrl+G sent, Ctrl+H nothing; bulk bar {len(shown)} actions without Hide; admin has Hide"

    def stale_hidden_parameter():
        # A stale `hidden=` in a URL must not break a non-admin's views (the server would
        # answer 403): the parameter is not sent.
        out = []
        for role in ("editor", "viewer"):
            b.goto(s.url(f"/?mock={role}"))
            b.wait_route("/")
            grid_ready(b)
            b.goto(s.url("/?hidden=true"))
            b.wait_route("/")
            grid_ready(b)
            check(not b.js("return !!$('.error-panel');"), f"{role}: error panel on /?hidden=true")
            check(not b.js("return !!$('[data-testid=filter-hidden]');"), f"{role}: a hidden-items control on the timeline")
            # The app's own calls (logged before the mock answers, 403s included).
            b.wait("(await import('/mock/mock.js')).callLog().some((c) => c.path === '/media/origins')", what=f"{role}: origins facet read")
            reads = b.js("return (await import('/mock/mock.js')).callLog().filter((c) => c.method === 'GET' && ['/media', '/media/buckets', '/media/origins'].includes(c.path));")
            check(any(r["path"] == "/media" for r in reads), f"{role}: no /media read: {reads[-3:]}")
            check(any(r["path"] == "/media/origins" for r in reads), f"{role}: no /media/origins read: {reads[-3:]}")
            check(not [r for r in reads if "hidden=" in r["query"]], f"{role}: a /media, /media/buckets or /media/origins read sent hidden: {reads}")
            # (A page load starts a fresh call log.)
            n0 = 0
            b.goto(s.url("/map?hidden=true"))
            b.wait_route("/map")
            b.wait("$('[data-testid=map]') && $('.map-filters')", what=f"{role}: map")
            b.wait(f"(await import('/mock/mock.js')).callLog().slice({n0}).some((c) => c.path === '/map/clusters')", what=f"{role}: map clusters read")
            check(not b.js("return !!$('.error-panel');"), f"{role}: error panel on /map?hidden=true")
            chips = b.js("return $$('.map-chip').map((c) => c.textContent);")
            check(not [c for c in chips if "idden" in c or "крыт" in c], f"{role}: hidden chip on the map: {chips}")
            clusters = [c for c in calls_since(n0) if c["path"] == "/map/clusters"]
            check(clusters and not [c for c in clusters if "hidden" in c["query"]], f"{role}: map clusters sent hidden: {clusters}")
            check(not b.js("return !!$('[data-testid=filter-hidden]');"), f"{role}: a hidden-items control on the map")
            # The ad-hoc search: no chip, no menu item, nothing sent.
            b.goto(s.url("/searches?kind=photo&hidden=only"))
            b.wait_route("/searches")
            grid_ready(b)
            check(not b.js("return !!$('.adhoc-chip[data-filter=hidden]');"), f"{role}: a hidden chip in the search bar")
            sreads = [c for c in calls_since(0) if c["method"] == "GET" and c["path"] == "/media"]
            check(sreads and not [r for r in sreads if "hidden=" in r["query"]], f"{role}: search sent hidden: {sreads}")
            b.click("$('[data-testid=adhoc-add]')")
            b.wait("$('.menu button')", what=f"{role}: add-filter menu")
            items = b.js("return $$('.menu button').map((x) => x.textContent);")
            check(not [i for i in items if "idden" in i], f"{role}: hidden items in the add-filter menu: {items}")
            b.key(ESC)
            out.append(f"{role}: {len(reads)} /media reads, {len(clusters)} cluster reads, {len(sreads)} search reads")
        return "; ".join(out)

    def admin_hidden_filter():
        # The administrator's three-state hidden filter: timeline and map selects; the
        # /media, /media/buckets and /map/clusters reads carry `hidden=`; Unhide is offered
        # wherever the listing lets hidden items in.
        def media_reads(value):
            b.wait("(await import('/mock/mock.js')).callLog().some((c) => c.path === '/media/origins')", what=f"hidden={value}: origins facet read")
            paths = ("/media", "/media/buckets", "/media/origins")
            calls = [c for c in calls_since(0) if c["method"] == "GET" and c["path"] in paths]
            sent = {dict(urllib.parse.parse_qsl(c["query"].lstrip("?"))).get("hidden") for c in calls}
            check({c["path"] for c in calls} == set(paths), f"hidden={value}: reads {calls[-4:]}")
            check(sent == {value}, f"hidden={value}: the reads sent hidden {sent}")
            return len(calls)

        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        grid_ready(b)
        opts = b.js("return $$('[data-testid=filter-hidden] option').map((o) => o.value);")
        check(opts == ["", "true", "only"], f"timeline hidden select options {opts}")
        hidden = b.js("return (await import('/mock/library.js')).hiddenIds();")
        check(hidden, "the mock library has no hidden items")
        out = []
        for value in ("true", "only"):
            b.goto(s.url(f"/?hidden={value}"))
            b.wait_route("/")
            grid_ready(b)
            check(b.js("return $('[data-testid=filter-hidden]').value;") == value, f"the select does not show {value}")
            b.wait(f"(await import('/mock/mock.js')).callLog().some((c) => c.path === '/media/buckets' && c.query.includes('hidden={value}'))", what=f"buckets with hidden={value}")
            out.append(f"{value}: {media_reads(value)} reads")
        # hidden=only lists hidden items only; Hide and Unhide are both offered.
        ids = b.js("return $$('.media-tile').slice(0, 3).map((t) => Number(t.dataset.id));")
        check(ids and all(i in hidden for i in ids), f"hidden=only shows non-hidden items: {ids}")
        click_tile(b, f"$('[data-id=\"{ids[0]}\"]')", ctrl=True)
        b.wait("!$('[data-testid=bulk-bar]').hidden", what="bulk bar")
        acts = b.js("return $$('[data-testid=bulk-bar] [data-action]').map((x) => x.dataset.action);")
        check("media.hide" in acts and "media.unhide" in acts, f"hidden=only bulk bar: {acts}")
        b.key(ESC)
        # Choosing "without hidden" navigates: no `hidden=`, no Unhide.
        b.js("fill($('[data-testid=filter-hidden]'), ''); return true;")
        b.wait("!new URLSearchParams(location.search).has('hidden')", what="hidden removed from the URL")
        grid_ready(b)
        b.wait(f"$('[data-testid=filter-hidden]').value === '' && $$('.media-tile:not(.is-video)').some((t) => !{json.dumps(hidden)}.includes(Number(t.dataset.id)))", what="timeline without hidden")
        tid = b.js(f"return $$('.media-tile:not(.is-video)').map((t) => Number(t.dataset.id)).find((id) => !{json.dumps(hidden)}.includes(id));")
        b.js(GRID + "G().selection.clear(); return true;")
        click_tile(b, f"$('[data-id=\"{tid}\"]')", ctrl=True)
        b.wait("!$('[data-testid=bulk-bar]').hidden", what="bulk bar")
        acts = b.js("return $$('[data-testid=bulk-bar] [data-action]').map((x) => x.dataset.action);")
        check("media.hide" in acts and "media.unhide" not in acts, f"plain timeline bulk bar: {acts}")
        b.key(ESC)
        # Choosing a value in the select navigates to it.
        b.js("fill($('[data-testid=filter-hidden]'), 'true'); return true;")
        b.wait("new URLSearchParams(location.search).get('hidden') === 'true'", what="select → hidden=true in the URL")
        grid_ready(b)
        # The map: the select shows the URL's value and the clusters read carries it.
        b.goto(s.url("/map?hidden=only"))
        b.wait_route("/map")
        b.wait("$('[data-testid=map]') && $('.map-filters [data-testid=filter-hidden]')", what="map hidden select")
        check(b.js("return $('.map-filters [data-testid=filter-hidden]').value;") == "only", "map select does not show hidden=only")
        b.wait("(await import('/mock/mock.js')).callLog().some((c) => c.path === '/map/clusters' && c.query.includes('hidden=only'))", what="clusters with hidden=only")
        b.js("fill($('.map-filters [data-testid=filter-hidden]'), 'true'); return true;")
        b.wait("new URLSearchParams(location.search).get('hidden') === 'true'", what="map: hidden=true in the URL")
        b.wait("(await import('/mock/mock.js')).callLog().some((c) => c.path === '/map/clusters' && c.query.includes('hidden=true'))", what="clusters with hidden=true")
        chips = b.js("return $$('.map-chip').map((c) => c.textContent);")
        check(not [c for c in chips if "idden" in c], f"a hidden chip next to the select: {chips}")
        out.append("map select only → true")
        return "; ".join(out)

    def origin_filter():
        # The timeline's origin select lists /media/origins (read without the origin
        # params); choosing the phone sends origin=device&origin_device=3; the viewer's
        # info panel names the origin.
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        grid_ready(b)
        b.wait("$('[data-testid=filter-origin] option[value=\"device:3\"]')", what="origin options")
        opts = b.js("return $$('[data-testid=filter-origin] option').map((o) => [o.value, o.textContent]);")
        values = [v for v, _ in opts]
        check(values == ["", "shotwell", "device", "device:3", "web"], f"origin options {opts}")
        check("Pixel 8" in dict(opts)["device:3"], f"phone option {opts}")
        n0 = calls_len()
        b.js("fill($('[data-testid=filter-origin]'), 'device:3'); return true;")
        b.wait("new URLSearchParams(location.search).get('origin') === 'device' && new URLSearchParams(location.search).get('origin_device') === '3'", what="origin in the URL")
        # The old view stays in the DOM (inert) until the new one resolves: wait for the grid
        # that carries the new filter, not for any ready grid.
        b.wait(f"{GX} && {GX}.source.filters.origin_device === 3 && $('[data-testid=media-grid]').dataset.ready === 'true' && $$('.media-tile').length > 0", 20, "the phone's grid")
        b.wait("$('[data-testid=filter-origin]').value === 'device:3'", what="select shows the phone")
        calls = calls_since(n0)
        media = [dict(urllib.parse.parse_qsl(c["query"].lstrip("?"))) for c in calls if c["method"] == "GET" and c["path"] == "/media"]
        check(media and all(q.get("origin") == "device" and q.get("origin_device") == "3" for q in media), f"/media reads {media[-3:]}")
        facet = [c["query"] for c in calls if c["path"] == "/media/origins"]
        check(facet and not [q for q in facet if "origin" in q], f"/media/origins read with origin params: {facet}")
        tid = tile_ids(1)[0]
        b.click(f"$('[data-id=\"{tid}\"]')")
        b.wait("$('[data-testid=viewer]') && $('[data-testid=viewer-origin]')", what="viewer info origin row")
        row = b.js("return norm($('[data-testid=viewer-origin]').textContent);")
        check(row == "phone “Pixel 8”", f"info panel origin {row!r}")
        b.key(ESC)
        b.wait("!new URLSearchParams(location.search).has('view')", what="viewer closed")
        # The map keeps the pair as one chip; removing it drops both parameters.
        b.goto(s.url("/map?origin=device&origin_device=3"))
        b.wait_route("/map")
        b.wait("$('[data-testid=map]') && $$('.map-chip').some((c) => c.textContent.includes('phone #3'))", what="map origin chip")
        b.wait("(await import('/mock/mock.js')).callLog().some((c) => c.path === '/map/clusters' && c.query.includes('origin_device=3'))", what="clusters with the phone")
        b.click("$$('.map-chip').find((c) => c.textContent.includes('phone #3')).querySelector('button')")
        b.wait("!new URLSearchParams(location.search).has('origin') && !new URLSearchParams(location.search).has('origin_device')", what="map origin chip removed")
        # A stale or hand-made URL: a phone id implies `device` whatever `origin` says, and an
        # invalid id is ignored (the server would refuse both pairs as sent).
        clusters = "(await import('/mock/mock.js')).callLog().filter((c) => c.path === '/map/clusters').map((c) => c.query)"
        b.goto(s.url("/map?origin=web&origin_device=3"))
        b.wait_route("/map")
        b.wait(f"{clusters}.length > 0", what="clusters read")
        sent = [dict(urllib.parse.parse_qsl(q.lstrip("?"))) for q in b.js(f"return {clusters};")]
        check(all(q.get("origin") == "device" and q.get("origin_device") == "3" for q in sent), f"map with a mismatched pair sent {sent}")
        check(not b.js("return !!$('.error-panel');"), "error panel on the map with a mismatched origin pair")
        b.goto(s.url("/map?origin=web&origin_device=0"))
        b.wait_route("/map")
        b.wait(f"{clusters}.length > 0", what="clusters read")
        sent = [dict(urllib.parse.parse_qsl(q.lstrip("?"))) for q in b.js(f"return {clusters};")]
        check(all(q.get("origin") == "web" and "origin_device" not in q for q in sent), f"map with phone id 0 sent {sent}")
        chips = b.js("return $$('.map-chip').map((c) => norm(c.textContent));")
        check(chips and not [c for c in chips if "phone" in c], f"the chip names the filter that is applied: {chips}")
        b.goto(s.url("/?origin_device=0"))
        b.wait_route("/")
        grid_ready(b)
        reads = b.js("return (await import('/mock/mock.js')).callLog().filter((c) => c.path === '/media').map((c) => c.query);")
        check(reads and not [q for q in reads if "origin" in q], f"timeline with phone id 0 sent {reads}")
        return f"{len(opts)} options; {len(media)} /media reads with the phone; info row {row!r}; map chip; stale pairs"

    def viewer_role_hides_actions():
        b.goto(s.url("/?mock=viewer"))
        b.wait_route("/")
        grid_ready(b)
        tid = tile_ids(1)[0]
        click_tile(b, f"$('[data-id=\"{tid}\"]')", ctrl=True)
        b.wait("!$('[data-testid=bulk-bar]').hidden", what="bulk bar")
        shown = b.js("return $$('[data-testid=bulk-bar] [data-action]').map((x) => x.dataset.action);")
        hidden = ["media.remove", "media.duplicate", "media.title", "media.comment", "editor.flipH", "editor.flipV", "editor.revert", "editor.enhance", "editor.paste", "media.rate", "media.hide"]
        check(not [a for a in hidden if a in shown], f"viewer role sees {shown}")
        n0 = log_len()
        for k in (">", "<"):
            b.key(k)
        key_chord(b, SHIFT, DELETE)
        time.sleep(0.5)
        check(not topDialog_open(), "a viewer got a dialog")
        b.key(ESC)
        b.click(f"$('[data-id=\"{tid}\"]')")
        b.wait("$('[data-testid=viewer]') && $('[data-testid=viewer-info] dl')", what="viewer")
        tools = b.js("return $$('.viewer-tools [data-action]').map((x) => x.dataset.action);")
        check("info" in tools and "remove" not in tools and "duplicate" not in tools, f"viewer toolbar for a viewer: {tools}")
        b.key(">")
        key_chord(b, SHIFT, DELETE)
        time.sleep(0.5)
        check(not topDialog_open(), "a viewer got a dialog in the viewer")
        check(log_len() == n0, f"a viewer sent {log_since(n0)}")
        b.key(ESC)
        nav = b.js("return $$('nav#nav a[data-nav]').map((a) => a.dataset.nav);")
        check("missing" not in nav and "folders" in nav, f"viewer sidebar {nav}")
        b.goto(s.url("/missing"))
        b.wait_route("/forbidden")
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        nav = b.js("return $$('nav#nav a[data-nav]').map((a) => a.dataset.nav);")
        check("missing" in nav and "folders" in nav, f"admin sidebar {nav}")
        return f"bulk bar {shown}; viewer toolbar {tools}; no Missing files for a viewer (/missing → forbidden)"

    def reads(path):
        return b.js(f"return (await import('/mock/library.js')).readLog().filter((r) => r.path === {json.dumps(path)});")

    def last_media_query():
        r = reads("/media")
        return dict(urllib.parse.parse_qsl(r[-1]["query"], keep_blank_values=True)) if r else None

    def missing_files():
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        b.click("$('nav#nav a[data-nav=missing]')")
        h1 = b.wait_route("/missing")
        grid_ready(b)
        # Checked before the test's own /media reads below, which would satisfy it too.
        check(any(dict(urllib.parse.parse_qsl(r["query"])).get("offline") == "true" for r in reads("/media")), "no /media?offline=true request")
        want = b.js("""const m = await import('/js/core/api.js'); const ids = []; let cursor;
          do { const p = await m.api.get('/media', { query: { offline: true, limit: 500, cursor } }); ids.push(...p.items.map((x) => x.id)); cursor = p.next; } while (cursor);
          return ids;""")
        check(len(want) >= 2, f"the mock library has {len(want)} missing files")
        b.wait(f"{GX}.source.complete && {GX}.source.total === {len(want)}", 15, "grid lists the missing files")
        shown = b.js("return $$('.media-tile').map((t) => Number(t.dataset.id));")
        check(shown and set(shown) <= set(want), f"tiles {shown} vs {want}")
        check(b.js("return $('nav#nav a[data-nav=missing]').getAttribute('aria-current');") == "page", "sidebar entry not current")
        # Select all, Remove from library (files kept).
        click_tile(b, f"$('[data-id=\"{shown[0]}\"]')", ctrl=True)
        b.click("$('.bulk-all')")
        b.wait(f"{GX}.selection.size === {len(want)}", what="all missing files selected")
        actions = b.js("return $$('[data-testid=bulk-bar] [data-action]').map((x) => x.dataset.action);")
        check("media.remove" in actions, f"bulk bar {actions}")
        n0 = log_len()
        b.click("$('[data-action=\"media.remove\"]')")
        b.wait("topDialog() && topDialog().querySelector('[data-testid=remove-dialog]')", what="remove dialog")
        b.click("byText('dialog[open] button.primary', 'Remove from library')")
        b.wait("byText('.toast', 'removed from the library (files kept)')", what="remove toast")
        b.wait("!$('.media-tile') && byText('.view-missing', 'No files are missing.')", 15, "page emptied")
        rm = [e["body"] for e in log_since(n0) if e["path"] == "/media/remove"]
        check(len(rm) == 1 and sorted(rm[0]["media"]) == sorted(want) and rm[0]["delete_files"] is False, f"remove {rm}")
        return f"h1={h1!r}; {len(want)} offline items listed, all removed (files kept)"

    def folders_view():
        DIR = "Дача & друзья #1 (50%)"
        SUB = DIR + "/Лето 2024"
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        b.click("$('nav#nav a[data-nav=folders]')")
        h1 = b.wait_route("/folders")
        b.wait("$$('.folder-roots > .folder-node').length === 2", what="two library roots")
        check(reads("/media/folders"), "no GET /media/folders")
        entries = b.js("const m = await import('/js/core/api.js'); return (await m.api.get('/media/folders')).folders;")
        by = {(e["root"], e["path"]): e for e in entries}
        check((1, "") in by and (2, "") in by and (2, DIR) in by and (2, SUB) in by, f"folders {sorted(by)[:8]}…")
        node = lambda root, path: f"$$('.folder-node').find((n) => n.dataset.root === '{root}' && n.dataset.path === {json.dumps(path)})"
        # Nesting by path prefix: 2024/05 inside 2024 inside root 1; the subfolder inside DIR.
        nested = b.js(f"""const y = {node(1, '2024')}; const m = {node(1, '2024/05')}; const d = {node(2, DIR)}; const sub = {node(2, SUB)};
          return {{ month: !!(y && m && y.contains(m) && {node(1, '')}.contains(y)), sub: !!(d && sub && d.contains(sub)),
                   label: norm(d.querySelector(':scope > .folder-row .folder-name').textContent), subLabel: norm(sub.querySelector('.folder-name').textContent),
                   total: norm(d.querySelector(':scope > .folder-row .folder-count').textContent) }};""")
        check(nested["month"] and nested["sub"] and nested["label"] == DIR and nested["subLabel"] == "Лето 2024", f"tree {nested}")
        check(nested["total"] == str(by[(2, DIR)]["total"]), f"count {nested['total']} vs {by[(2, DIR)]}")
        # The folder whose name needs escaping: its own items only.
        b.js(f"{node(2, DIR)}.querySelector(':scope > .folder-row .folder-link').click(); return true;")
        b.wait(f"new URLSearchParams(location.search).get('path') === {json.dumps(DIR)} && $('[data-testid=folders-crumbs]') && {GX} && {GX}.source.complete && {GX}.source.total === {by[(2, DIR)]['count']}", 15, "folder grid")
        q = last_media_query()
        check(q.get("folder_root") == "2" and q.get("folder") == DIR and "subfolders" not in q, f"/media query {q}")
        keys = b.js("return [...new URLSearchParams(location.search).keys()];")
        check(sorted(keys) == ["path", "root"], f"URL keys {keys} ({b.js('return location.search;')})")
        crumbs = b.js("return $$('[data-testid=folders-crumbs] li').map((x) => norm(x.textContent));")
        check(crumbs == ["Library folder 2", DIR], f"breadcrumb {crumbs}")
        tid = b.js("return Number($('.media-tile').dataset.id);")
        rel = b.js(f"const m = await import('/js/core/api.js'); return (await m.api.get('/media/{tid}')).files[0].rel_path;")
        check(rel.startswith(DIR + "/") and not rel.startswith(SUB + "/"), f"item {tid} at {rel}")
        current = b.js(f"return {node(2, DIR)}.querySelector(':scope > .folder-row .folder-link').getAttribute('aria-current');")
        check(current == "page", "the chosen folder is not marked current")
        # Include subfolders.
        b.click("$('[data-testid=folders-subfolders]')")
        b.wait(f"new URLSearchParams(location.search).get('sub') === '1' && {GX} && {GX}.source.complete && {GX}.source.total === {by[(2, DIR)]['total']}", 15, "with subfolders")
        q = last_media_query()
        check(q.get("folder_root") == "2" and q.get("folder") == DIR and q.get("subfolders") == "true", f"/media query {q}")
        # The subfolder (opened in the tree: an ancestor of the chosen folder is open).
        b.js(f"{node(2, SUB)}.querySelector('.folder-link').click(); return true;")
        b.wait(f"new URLSearchParams(location.search).get('path') === {json.dumps(SUB)} && {GX} && {GX}.source.complete && {GX}.source.total === {by[(2, SUB)]['total']}", 15, "subfolder grid")
        crumbs = b.js("return $$('[data-testid=folders-crumbs] li').map((x) => norm(x.textContent));")
        check(crumbs == ["Library folder 2", DIR, "Лето 2024"], f"breadcrumb {crumbs}")
        # The root itself (path ""): no `folder` parameter; only what sits directly in it.
        b.click("$('[data-testid=folders-subfolders]')")
        # (The view re-renders: wait for tree links without `sub=1`.)
        b.wait("!new URLSearchParams(location.search).has('sub') && $$('.folder-link').length > 0 && !$$('.folder-link').some((a) => a.search.includes('sub=1'))", what="subfolders off")
        b.js(f"{node(1, '')}.querySelector(':scope > .folder-row .folder-link').click(); return true;")
        b.wait(f"new URLSearchParams(location.search).get('root') === '1' && new URLSearchParams(location.search).get('path') === '' && {GX} && {GX}.source.complete && {GX}.source.total === {by[(1, '')]['count']}", 15, "root 1 itself")
        q = last_media_query()
        check(q.get("folder_root") == "1" and "folder" not in q and "subfolders" not in q, f"/media query {q}")
        check(by[(1, "")]["count"] > 0, "root 1 holds no items directly")
        # Viewer from the folder grid; Back to the tree keeps the folder.
        b.click("$('.media-tile')")
        b.wait("$('[data-testid=viewer]') && !$('[data-testid=viewer]').hidden && location.search.includes('view=')", what="viewer over the folder")
        b.key(ESC)
        b.wait("!location.search.includes('view=') && new URLSearchParams(location.search).get('root') === '1'", what="viewer closed, folder kept")
        return f"h1={h1!r}; {len(entries)} folders in 2 roots; {DIR!r}: {by[(2, DIR)]['count']} direct / {by[(2, DIR)]['total']} with subfolders; root 1 itself: {by[(1, '')]['count']}"

    def topDialog_open():
        return b.js("return !!topDialog();")

    def viewer_navigation():
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        grid_ready(b)
        hist = b.js("return history.length;")
        b.click("$$('.media-tile:not(.is-video)')[0]")
        b.wait("$('[data-testid=viewer]') && !$('[data-testid=viewer]').hidden && /[?&]view=\\d+/.test(location.search)", what="viewer open with ?view=")
        first = b.js("return Number(new URLSearchParams(location.search).get('view'));")
        b.wait(f"$('[data-testid=viewer]').dataset.id === '{first}' && $('[data-testid=viewer-info] dl')", what="info panel")
        b.key(RIGHT)
        b.wait(f"Number(new URLSearchParams(location.search).get('view')) !== {first}", what="ArrowRight → next item")
        b.key(LEFT)
        b.wait(f"Number(new URLSearchParams(location.search).get('view')) === {first}", what="ArrowLeft → back")
        check(b.js("return history.length;") == hist + 1, "moving in the viewer must replace the history entry")
        # Wheel zoom and double-click toggle.
        b.wait("!$('.viewer-canvas').hidden", what="image canvas")
        z0 = b.js("return $('[data-testid=viewer]') && $('.viewer-canvas').style.getPropertyValue('--s');")
        b.bidi.send("input.performActions", {"context": b.ctx, "actions": [{
            "type": "wheel", "id": "wheel", "actions": [
                {"type": "scroll", "x": 300, "y": 300, "deltaX": 0, "deltaY": -600, "origin": "viewport"}]}]})
        b.wait(f"Number($('.viewer-canvas').style.getPropertyValue('--s')) > {float(z0 or 0)} * 1.5", what="wheel zoomed in")
        b.wait("$('[data-testid=viewer-stage]').classList.contains('zoomed')", what="zoomed state")
        key_chord(b, CTRL, "0")
        b.wait("!$('[data-testid=viewer-stage]').classList.contains('zoomed')", what="Ctrl+0 fits")
        # Escape closes and returns to the grid entry (Back semantics).
        b.key(ESC)
        b.wait("(!$('[data-testid=viewer]') || $('[data-testid=viewer]').hidden) && !location.search.includes('view=')", what="Escape closes")
        check(b.js("return document.activeElement.classList.contains('media-tile');"), "focus not back on the grid")
        # Browser Back closes it too.
        b.click("$$('.media-tile:not(.is-video)')[1]")
        b.wait("$('[data-testid=viewer]') && !$('[data-testid=viewer]').hidden", what="viewer reopened")
        b.js("history.back(); return true;")
        b.wait("(!$('[data-testid=viewer]') || $('[data-testid=viewer]').hidden) && !location.search.includes('view=')", what="Back closes")
        # Escape (a Back traversal) and a click into another tile at once: the viewer
        # must end up open on the clicked item, not be closed by the late traversal.
        b.click("$$('.media-tile:not(.is-video)')[0]")
        b.wait("$('[data-testid=viewer]') && !$('[data-testid=viewer]').hidden && /[?&]view=\\d+/.test(location.search)", what="viewer open")
        target = b.js("return Number($$('.media-tile:not(.is-video)')[2].dataset.id);")
        b.key(ESC)
        b.js("$$('.media-tile:not(.is-video)')[2].click(); return true;")
        b.wait(f"new URLSearchParams(location.search).get('view') === '{target}' && $('[data-testid=viewer]') && !$('[data-testid=viewer]').hidden && $('[data-testid=viewer]').dataset.id === '{target}'", what="re-opened on the clicked item")
        time.sleep(1.2)
        check(b.js(f"return new URLSearchParams(location.search).get('view') === '{target}' && !$('[data-testid=viewer]').hidden;"), "the viewer was closed again by the earlier Back")
        b.key(ESC)
        b.wait("!location.search.includes('view=')", what="closed")
        return f"open {first}, →/←, wheel zoom, Ctrl+0, Esc, Back; Esc + immediate click → {target}"

    def viewer_deep_link_and_edit():
        # An item far down the timeline, linked directly.
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        grid_ready(b)
        target = b.js(GRID + "const segs = G().source.segments; return segs[Math.floor(segs.length / 2)].firstDay;")
        some = b.js(GRID + """
          const segs = G().source.segments; const s = segs[Math.floor(segs.length / 2)];
          await G().loadSegment(s); return s.items[Math.min(3, s.items.length - 1)].id;""")
        b.goto(s.url(f"/?view={some}"))
        b.wait_route("/")
        b.wait(f"$('[data-testid=viewer]') && $('[data-testid=viewer]').dataset.id === '{some}' && $('[data-testid=viewer-info] dl')", 20, "deep-linked viewer")
        b.wait("!$('.viewer-next').disabled", 15, "neighbours known after a deep link")
        # Title edit (PATCH) and rating star.
        b.js("const i = $('[data-field=title]'); fill(i, 'Smoke title'); i.dispatchEvent(new Event('change')); return true;")
        b.wait("norm($('.viewer-title').textContent) === 'Smoke title'", what="title saved")
        b.click("$$('.viewer-info .star')[1]")
        b.wait("$$('.viewer-info .star.on').length === 2", what="2 stars")
        # Date edit dialog: shift by one day.
        b.click("$('[data-action=edit-date]')")
        b.wait("topDialog() && topDialog().querySelector('input[name=mode][value=shift]')", what="date dialog")
        b.js("const d = topDialog(); d.querySelector('input[value=shift]').click(); fill(d.querySelector('input[name=days]'), '1'); return true;")
        b.click("byText('dialog[open] button.primary', 'Save')")
        b.wait("!topDialog()", what="date dialog closed")
        b.key(ESC)
        b.wait("!location.search.includes('view=')", what="closed")
        return f"deep link {some} (segment {target}); title, rating, date shift"

    def video_and_live():
        # Right after a deep-linked viewer closed (previous step): a fresh navigation
        # must land where it was sent.
        b.goto(s.url("/?mock=1"))
        b.wait("location.search === '?mock=1' && document.documentElement.dataset.routeState === 'ready'", what="fresh timeline")
        grid_ready(b)
        time.sleep(0.5)
        check(b.js("return location.search;") == "?mock=1", "the fresh navigation was replaced")
        vid = b.js(GRID + "const g = G(); for (const s of g.source.segments) { await g.loadSegment(s); const v = (s.items || []).find((x) => x.kind === 'video'); if (v) return v.id; } return null;")
        check(vid, "no video in the mock library")
        b.goto(s.url(f"/?view={vid}"))
        b.wait("$('[data-testid=viewer]') && $('.viewer-video')", 15, "video element")
        src = b.js("return $('.viewer-video').getAttribute('src');")
        # The mock serves an SVG: the stream fails, the original is tried, then a notice.
        b.wait("!$('.viewer-notice').hidden || $('.viewer-video').readyState > 0", 15, "fallback handled")
        b.key(ESC)
        # If the route had not finished rendering, closing the deep-linked viewer re-renders
        # the timeline with a new grid: wait for it before using it.
        b.wait("!$('[data-testid=viewer]') && document.documentElement.dataset.routeState === 'ready'", 15, "viewer closed")
        grid_ready(b)
        live = b.js(GRID + "const g = G(); for (const s of g.source.segments) { await g.loadSegment(s); const v = (s.items || []).find((x) => x.live); if (v) return v.id; } return null;")
        check(live, "no Live Photo in the mock library")
        b.goto(s.url(f"/?view={live}"))
        b.wait("$('.viewer-live') && !$('.viewer-live').hidden && $('[data-testid=viewer-info] dl')", 15, "Live Photo button")
        b.click("$('.viewer-live')")
        # GET /stream answers 503 + Retry-After while the movie is prepared: progress, retry.
        b.wait("!$('[data-testid=live-status]').hidden && norm($('[data-testid=live-status]').textContent).startsWith('Preparing the Live Photo movie')", 10, "preparing progress")
        # (The mock serves an SVG: the stream, then the movie file fail to play → offer the file.)
        b.wait("!$('.viewer-notice').hidden && $('[data-action=live-download]')", 20, "movie offered for download")
        href = b.js("return $('[data-action=live-download]').getAttribute('href');")
        b.click("$('[data-action=live-dismiss]')")
        b.wait("$('.viewer-notice').hidden", what="notice dismissed")
        b.key(ESC)
        return f"video {vid} src {src}; live photo {live}: 503 → retry → stream → file fallback → download {href}"

    def version_switcher():
        raw = b.js(GRID + "const g = G(); for (const s of g.source.segments) { await g.loadSegment(s); const v = (s.items || []).find((x) => x.format === 'raw'); if (v) return v.id; } return null;")
        check(raw, "no RAW item in the mock library")
        b.goto(s.url(f"/?view={raw}"))
        b.wait("$('[data-testid=viewer]') && $('.viewer-files [data-action=show-version]')", 15, "version buttons")
        b.click("$('.viewer-files [data-action=show-version][data-file-id=master]')")
        b.wait("$$('.viewer-file').some((li) => norm(li.textContent).startsWith('Master') && norm(li.textContent).includes('shown'))", 15, "master shown")
        b.wait("$('.viewer-files [data-action=show-version]:not([data-file-id=master])')", what="the development can be chosen again")
        b.key(ESC)
        return f"RAW {raw}: PATCH current_file → master shown"

    def trash_restore_purge():
        b.goto(s.url("/trash?mock=1&mock_reauth=1"))
        b.wait_route("/trash")
        grid_ready(b)
        n = b.js(GRID + "return G().source.total;")
        check(n > 0, "trash empty")
        click_tile(b, "$$('.media-tile')[0]", ctrl=True)
        b.click("$('[data-action=\"media.restore\"]')")
        b.wait(f"$('[data-testid=media-grid]')._grid.source.total === {n - 1} || $$('.media-tile').length < {n}", what="restored item left the trash")
        b.wait(f"{GX}.selection.size === 0")
        click_tile(b, "$$('.media-tile')[0]", ctrl=True)
        b.wait("!$('[data-testid=bulk-bar]').hidden && $('[data-action=\"media.purge\"]')", what="purge action")
        b.click("$('[data-action=\"media.purge\"]')")
        b.click("byText('dialog[open] button.primary', 'Delete permanently')")
        b.wait("byText('dialog[open] h2', 'Confirm it is you')", what="re-auth for purge")
        b.js("const f = topDialog().querySelector('form[data-form=password-login]'); fill(f.password, 'pw'); f.requestSubmit(); return true;")
        b.wait("topDialog() && topDialog().querySelector('input[name=code]')", what="second factor")
        b.js("const f = topDialog().querySelector('form'); fill(f.code, '123456'); f.requestSubmit(); return true;")
        b.wait("byText('.toast', 'deleted')", 15, "purged after re-auth")
        return f"{n} in trash; restore 1; purge 1 after re-auth"

    def last_import_and_hidden():
        b.goto(s.url("/last-import"))
        b.wait_route("/last-import")
        grid_ready(b)
        opts = b.js("return $$('select[name=roll] option').map((o) => o.value);")
        check(len(opts) > 1, f"rolls {opts}")
        b.js(f"fill($('select[name=roll]'), '{opts[1]}'); return true;")
        b.wait(f"location.search === '?roll={opts[1]}' && document.documentElement.dataset.routeState === 'ready'", what="roll in URL")
        grid_ready(b)
        b.goto(s.url("/hidden"))
        b.wait_route("/hidden")
        grid_ready(b)
        b.wait("$$('.media-tile').length > 0", 20, "hidden items")
        h = b.js(GRID + "return { f: G().source.filters.hidden, all: $$('.media-tile').every((t) => t.classList.contains('is-hidden')), complete: G().source.complete, count: norm($('[data-testid=library-count]').textContent) };")
        check(h["f"] == "only" and h["all"] and h["complete"] and h["count"], f"hidden=only view {h}")
        hid = b.js("return Number($$('.media-tile')[0].dataset.id);")
        click_tile(b, "$$('.media-tile')[0]", ctrl=True)
        b.click("$('[data-action=\"media.unhide\"]')")
        b.wait(f"!$('[data-id=\"{hid}\"]')", what="unhidden item left the view")
        return f"{len(opts)} rolls; unhide {hid}"

    def live_refresh():
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        grid_ready(b)
        tid = b.js("return Number($$('.media-tile')[0].dataset.id);")
        # Let the follower finish its initial catch-up first.
        b.js("const c = await import('/js/media/changes.js'); await c.pollChangesNow(); await c.pollChangesNow(); return true;")
        # A change from "elsewhere": straight through the transport, no bus event.
        b.js(f"const m = await import('/js/core/api.js'); await m.api.patch('/media/{tid}', {{ rating: 1, flagged: true }}); return true;")
        b.js("const c = await import('/js/media/changes.js'); await c.pollChangesNow(); return true;")
        b.wait(f"$('[data-id=\"{tid}\"] .media-stars') && $('[data-id=\"{tid}\"] .media-stars').textContent === '★' && !!$('[data-id=\"{tid}\"] .media-flag')", 15, "tile updated from /changes")
        return f"item {tid} refreshed from /changes"

    def russian():
        b.goto(s.url("/settings"))
        b.wait_route("/settings")
        b.js("fill($('select[name=lang]'), 'ru'); return true;")
        b.wait("document.documentElement.lang === 'ru'")
        b.goto(s.url("/"))
        b.wait_route("/")
        grid_ready(b)
        click_tile(b, "$$('.media-tile')[0]", ctrl=True)
        label = b.js("return norm($('.bulk-count').textContent);")
        b.click("$$('.media-tile')[1]")  # selection mode: toggles
        b.key(ESC)
        b.click("$$('.media-tile')[0]")
        b.wait("$('[data-testid=viewer]') && $('[data-testid=viewer-info] dl')", what="viewer in Russian")
        # (The toolbar is rebuilt when the detail arrives: click the current button.)
        b.wait("$('.viewer-tools [data-action=remove]')", what="remove button")
        b.js("$('.viewer-tools [data-action=remove]').click(); return true;")
        b.wait("topDialog() && topDialog().querySelector('[data-testid=remove-dialog]')", what="remove dialog in Russian")
        rm = b.js("return norm(topDialog().querySelector('h2').textContent);")
        check(rm == "Убрать 1 файл из библиотеки?", f"remove dialog title {rm!r}")
        b.click("byText('dialog[open] button', 'Отмена')")
        b.wait("!topDialog()", what="remove dialog cancelled")
        b.key(ESC)
        b.goto(s.url("/settings"))
        b.wait_route("/settings")
        b.js("fill($('select[name=lang]'), 'auto'); return true;")
        b.wait("document.documentElement.lang === 'en'")
        return f"bulk bar '{label}'"

    def phone_touch():
        b.viewport(390, 844)
        try:
            b.goto(s.url("/"))
            b.wait_route("/")
            grid_ready(b)
            check(b.js("return document.documentElement.scrollWidth <= innerWidth + 1;"), "horizontal overflow")
            sid = b.element("$$('.media-tile')[2]")
            b.bidi.send("input.performActions", {"context": b.ctx, "actions": [{
                "type": "pointer", "id": "finger", "parameters": {"pointerType": "touch"},
                "actions": [
                    {"type": "pointerMove", "x": 0, "y": 0, "origin": {"type": "element", "element": {"sharedId": sid}}},
                    {"type": "pointerDown", "button": 0},
                    {"type": "pause", "duration": 700},
                    {"type": "pointerUp", "button": 0},
                ]}]})
            b.wait("$$('.media-tile.selected').length === 1", what="long press selects")
            b.click("$$('.media-tile')[3]")
            b.wait("$$('.media-tile.selected').length === 2", what="tap toggles in selection mode")
            b.key(ESC)
            return "long press + tap"
        finally:
            b.viewport(1280, 900)

    s.step("timeline renders (mock)", timeline_renders)
    s.step("URL filters: kind, rating, sort/order, flagged", url_filters)
    s.step("mouse selection: ctrl, shift range, day, Escape", mouse_selection)
    s.step("keyboard navigation and selection", keyboard_navigation)
    s.step("rating/flag/trash keys, bulk rating, undo", rating_flag_trash_keys)
    s.step("rating > / < (each from its own rating, clamped), menu", rating_step_keys)
    s.step("bulk: flip H/V, revert (confirm), title, comment", bulk_edit_ops)
    s.step("bulk: duplicate, remove from library (keep / trash files)", bulk_duplicate_remove)
    s.step("viewer: > / <, duplicate, remove from library", viewer_new_actions)
    s.step("hosted viewer: no remove / duplicate", hosted_viewer_no_list_actions)
    s.step("viewer role: no editing actions", viewer_role_hides_actions)
    s.step("editor role: no Ctrl+H, no Hide action (admin has it)", editor_no_hiding)
    s.step("stale hidden= in the URL (editor, viewer)", stale_hidden_parameter)
    s.step("admin hidden filter: timeline + map selects, Unhide", admin_hidden_filter)
    s.step("origin filter: select from /media/origins, phone, info row", origin_filter)
    s.step("missing files: offline items, remove from library", missing_files)
    s.step("folders: tree per root, folder / subfolders / root itself", folders_view)
    s.step("viewer: open, navigate, zoom, close, Back", viewer_navigation)
    s.step("viewer: deep link, edit title/rating/date", viewer_deep_link_and_edit)
    s.step("viewer: video fallback, Live Photo (503 → retry → fallback)", video_and_live)
    s.step("viewer: version switcher (current_file)", version_switcher)
    s.step("trash: restore, purge with re-auth", trash_restore_purge, allow=("ApiError",))
    s.step("last import picker, hidden + unhide", last_import_and_hidden)
    s.step("live refresh from /changes", live_refresh)
    s.step("Back restores the timeline position", back_restores_position)
    s.step("Russian UI", russian)
    s.step("phone: long press selection", phone_touch)
    s.step("virtualisation: 50 000 items", virtualisation_50k)
    s.step("scrubber: drag, End, Home", scrubber_jump)


# ----------------------------------------------------------------------------- real server

def make_library(src: pathlib.Path):
    """JPEGs over several months (EXIF dates), one without a date, one video."""
    from PIL import Image  # python3-pil
    src.mkdir(parents=True, exist_ok=True)
    shapes = [(640, 480), (480, 640), (800, 400), (600, 600)]
    n = 0
    for month in range(1, 7):
        for day in (3, 17):
            for k in range(3):
                w, h = shapes[(month + day + k) % len(shapes)]
                im = Image.new("RGB", (w, h), ((month * 40) % 256, (day * 9) % 256, (k * 70) % 256))
                ex = Image.Exif()
                ex[0x8769] = {0x9003: datetime.datetime(2023, month, day, 10 + k, 0, 0).strftime("%Y:%m:%d %H:%M:%S")}
                im.save(src / f"img_{month:02d}_{day:02d}_{k}.jpg", exif=ex, quality=80)
                n += 1
    Image.new("RGB", (500, 375), (90, 90, 90)).save(src / "nodate.jpg", quality=80)
    n += 1
    if shutil.which("ffmpeg"):
        subprocess.run(["ffmpeg", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=10", "-t", "2",
                        "-pix_fmt", "yuv420p", str(src / "clip.mp4")], check=True)
        n += 1
    return n


def real_suite(s: Suite, server: GalleryServer, binary: str):
    b = s.b
    st = {}

    def import_and_render():
        src = server.dir / "src"
        n = make_library(src)
        r = subprocess.run([binary, "--config", str(server.dir / "gallery.toml"), "import", str(src)],
                           capture_output=True, text=True, timeout=300)
        check(r.returncode == 0, "gallery import failed:\n" + (r.stdout + r.stderr)[-2000:])
        b.goto(s.url("/"))
        b.wait_route("/")
        grid_ready(b, 30)
        info = b.js(GRID + "return { total: G().source.total, tiles: $$('.media-tile').length, days: $$('.media-day').length, undated: G().source.segments.some((x) => x.undated) };")
        check(info["total"] == n, f"timeline total {info['total']} != imported {n}")
        st["n"] = n
        # Day segments load /media?local_from=&local_to= (exactly their bucket counts);
        # the "No date" section loads /media?undated=true.
        segs = b.js(GRID + """
          const out = [];
          for (const s of G().source.segments) {
            await G().loadSegment(s);
            out.push({ key: s.key, undated: !!s.undated, count: s.count, n: s.items.length, dated: s.items.filter((it) => it.taken_at).length });
          }
          return out;""")
        check(all(x["n"] == x["count"] for x in segs), f"segment counts {segs}")
        nd = [x for x in segs if x["undated"]]
        # (nodate.jpg, and the generated clip when ffmpeg wrote no creation time.)
        check(len(nd) == 1 and nd[0]["n"] >= 1 and nd[0]["dated"] == 0, f"No date section {nd}")
        return f"imported {n}; {info}; {len(segs)} segments match their buckets, No date = {nd[0]['n']}"

    def thumbnails_settle():
        # Every tile either shows its thumbnail or the placeholder after a 503.
        b.js("window.scrollTo(0, document.documentElement.scrollHeight); return true;")
        b.wait("$$('.media-tile').length > 0", 10)
        b.js("window.scrollTo(0, 0); return true;")
        # (Tiles in the overscan beyond the loader's margin are not requested at all.)
        b.wait("$$('.media-tile').filter((t) => { const r = t.getBoundingClientRect(); return r.bottom > 0 && r.top < innerHeight; }).every((t) => t.querySelector('img.loaded') || t.classList.contains('thumb-error')) && $$('.media-tile img.loaded, .media-tile.thumb-error').length > 0", 60, "visible thumbnails settled")
        res = b.js("return { ok: $$('.media-tile img.loaded').length, failed: $$('.media-tile.thumb-error').length };")
        probe = b.js("const r = await fetch($('.media-tile') ? '/api/v1/media/' + $('.media-tile').dataset.id + '/thumb/256' : '/'); let code = null; try { code = (await r.json()).error.code; } catch {} return { status: r.status, code };")
        check(probe["status"] == 200 or (probe["status"] == 503 and probe["code"] == "derivative_unavailable"), f"thumb route {probe}")
        return f"{res['ok']} loaded, {res['failed']} placeholders (thumb route {probe['status']} {probe['code'] or ''})"

    def viewer_and_edits():
        b.click("$$('.media-tile:not(.is-video)')[0]")
        b.wait("$('[data-testid=viewer]') && $('[data-testid=viewer-info] dl') && $('.viewer-files')", 20, "viewer with info")
        vid = b.js("return Number($('[data-testid=viewer]').dataset.id);")
        path = b.js("return norm($('.viewer-path').textContent);")
        b.wait("$('.viewer-img').classList.contains('loaded') || !$('.viewer-notice').hidden", 30, "preview or 'not available yet' notice")
        b.js("const i = $('[data-field=title]'); fill(i, 'Real title'); i.dispatchEvent(new Event('change')); i.blur(); $('[data-testid=viewer]').focus(); return true;")
        b.wait("norm($('.viewer-title').textContent) === 'Real title'", what="title saved")
        b.key("5")
        b.wait("$$('.viewer-info .star.on').length === 5", what="5 stars")
        key_chord(b, CTRL, "g")
        b.wait("$('[data-field=flagged]').checked", what="flagged")
        d = b.js(f"const r = await fetch('/api/v1/media/{vid}'); return await r.json();")
        check(d["title"] == "Real title" and d["rating"] == 5 and d["flagged"] is True, f"server state {d.get('title')} {d.get('rating')} {d.get('flagged')}")
        b.key(RIGHT)
        b.wait(f"$('[data-testid=viewer]').dataset.id !== '{vid}'", what="next")
        b.key(ESC)
        b.wait("!location.search.includes('view=')")
        st["edited"] = vid
        return f"media {vid} ({path}): title, 5★, flag persisted"

    def video_viewer():
        vid = b.js(GRID + "const g = G(); for (const s of g.source.segments) { await g.loadSegment(s); const v = (s.items || []).find((x) => x.kind === 'video'); if (v) return v.id; } return null;")
        if not vid:
            return "no video imported (ffmpeg missing?)"
        b.goto(s.url(f"/?view={vid}"))
        b.wait("$('.viewer-video')", 20, "video element")
        b.wait("$('.viewer-video').readyState > 0 || !$('.viewer-notice').hidden || $('.viewer-video').getAttribute('src').includes('/original')", 30, "stream plays or falls back")
        src = b.js("return $('.viewer-video').getAttribute('src');")
        b.key(ESC)
        return f"video {vid}: {src}"

    def flagged_hidden_trash_views():
        b.goto(s.url("/flagged"))
        b.wait_route("/flagged")
        grid_ready(b)
        check(b.js(f"return !!$('[data-id=\"{st['edited']}\"]');"), "flagged item not in /flagged")
        b.goto(s.url("/"))
        b.wait_route("/")
        grid_ready(b)
        tid = b.js("return Number($$('.media-tile')[1].dataset.id);")
        b.js(f"$('[data-id=\"{tid}\"]').focus(); return true;")
        key_chord(b, CTRL, "h")
        b.wait(f"!$('[data-id=\"{tid}\"]')", what="hidden item left the timeline")
        b.goto(s.url("/hidden"))
        b.wait_route("/hidden")
        grid_ready(b)
        b.wait(f"!!$('[data-id=\"{tid}\"]')", 15, "item in /hidden")
        h = b.js(GRID + "return { f: G().source.filters.hidden, total: G().source.total, complete: G().source.complete, tiles: $$('.media-tile').length };")
        check(h["f"] == "only" and h["complete"] and h["total"] == 1 and h["tiles"] == 1, f"/hidden (hidden=only) {h}")
        click_tile(b, f"$('[data-id=\"{tid}\"]')", ctrl=True)
        b.click("$('[data-action=\"media.unhide\"]')")
        b.wait(f"!$('[data-id=\"{tid}\"]')", what="unhidden")
        b.goto(s.url("/"))
        b.wait_route("/")
        grid_ready(b)
        b.js(f"$('[data-id=\"{tid}\"]').focus(); return true;")
        b.key(DELETE)
        b.wait(f"!$('[data-id=\"{tid}\"]')", what="trashed")
        b.goto(s.url("/trash"))
        b.wait_route("/trash")
        grid_ready(b)
        b.wait(f"!!$('[data-id=\"{tid}\"]')", 15, "item in /trash")
        click_tile(b, f"$('[data-id=\"{tid}\"]')", ctrl=True)
        b.click("$('[data-action=\"media.restore\"]')")
        b.wait(f"!$('[data-id=\"{tid}\"]')", what="restored")
        return f"flagged {st['edited']}; hide/unhide/trash/restore {tid}"

    def bulk_date_shift():
        b.goto(s.url("/"))
        b.wait_route("/")
        grid_ready(b)
        tid = b.js("return Number($$('.media-tile:not(.is-video)')[0].dataset.id);")
        before = b.js(f"return (await (await fetch('/api/v1/media/{tid}')).json()).taken_at;")
        click_tile(b, f"$('[data-id=\"{tid}\"]')", ctrl=True)
        b.click("$('[data-action=\"media.date\"]')")
        b.wait("topDialog() && topDialog().querySelector('input[value=shift]')", what="date dialog")
        b.js("const d = topDialog(); d.querySelector('input[value=shift]').click(); fill(d.querySelector('input[name=hours]'), '-2'); return true;")
        b.click("byText('dialog[open] button.primary', 'Save')")
        b.wait("!topDialog()")
        b.wait(f"(async () => (await (await fetch('/api/v1/media/{tid}')).json()).taken_at.utc !== {json.dumps(before['utc'] if before else None)})()", 10, "time shifted on the server")
        after = b.js(f"return (await (await fetch('/api/v1/media/{tid}')).json()).taken_at;")
        b.key(ESC)
        return f"{before and before['local']} → {after['local']}"

    def last_import():
        b.goto(s.url("/last-import"))
        b.wait_route("/last-import")
        grid_ready(b)
        n = b.js(GRID + "return G().source.total;")
        info = b.js("return $('[data-testid=roll-info]') ? norm($('[data-testid=roll-info]').textContent) : null;")
        check(n >= st["n"] - 2, f"last import has {n} items")
        return f"{n} items; {info}"

    def live_refresh():
        b.goto(s.url("/"))
        b.wait_route("/")
        grid_ready(b)
        b.js("const c = await import('/js/media/changes.js'); await c.pollChangesNow(); return true;")
        tid = b.js("return Number($$('.media-tile')[0].dataset.id);")
        b.js(f"await fetch('/api/v1/media/{tid}', {{ method: 'PATCH', headers: {{ 'Content-Type': 'application/json', 'X-Requested-With': 'gallery' }}, body: JSON.stringify({{ rating: 2 }}) }}); return true;")
        b.js("const c = await import('/js/media/changes.js'); await c.pollChangesNow(); return true;")
        b.wait(f"$('[data-id=\"{tid}\"] .media-stars') && $('[data-id=\"{tid}\"] .media-stars').textContent === '★★'", 15, "tile refreshed from /changes")
        return f"item {tid} refreshed"

    def parity_features():
        """Folders, missing files, events order, duplicate, remove and the bulk
        adjustment ops against the real server (the mock suite covers the UI details)."""
        api = "const m = await import('/js/core/api.js');"
        # Folders: the tree and the folder filter, as the Folders view requests them.
        b.goto(s.url("/folders"))
        b.wait_route("/folders")
        b.wait("$$('.folder-roots > .folder-node').length >= 1", what="library roots")
        tree = b.js(api + "return (await m.api.get('/media/folders')).folders;")
        root = next((f for f in tree if f["path"] == ""), None)
        leaf = max((f for f in tree if f["path"] and f["count"] > 0), key=lambda f: f["count"], default=None)
        check(root and leaf, f"folders {tree}")
        check(root["total"] == sum(f["count"] for f in tree if f["root"] == root["root"]), f"root total {root}")
        b.goto(s.url("/folders?" + urllib.parse.urlencode({"root": leaf["root"], "path": leaf["path"]})))
        b.wait(f"{GX} && {GX}.source.complete && {GX}.source.total === {leaf['count']}", 20, f"folder {leaf['path']} lists {leaf['count']} items")
        top = leaf["path"].split("/")[0]
        top_total = next(f["total"] for f in tree if f["root"] == leaf["root"] and f["path"] == top)
        b.goto(s.url("/folders?" + urllib.parse.urlencode({"root": leaf["root"], "path": top, "sub": "1"})))
        b.wait(f"{GX} && {GX}.source.complete && {GX}.source.total === {top_total}", 20, f"{top} with subfolders lists {top_total} items")
        # Missing files: nothing is offline here; the page and the filter work.
        b.goto(s.url("/missing"))
        b.wait_route("/missing")
        grid_ready(b)
        check(b.js(GRID + "return G().source.total;") == 0, "an imported library has no missing files")
        # A file that disappears is listed after a rescan, alone; it leaves the page once
        # it is back.
        master = "(d) => d.files.find((f) => f.role === 'master').rel_path"
        victim = b.js(api + f"""const it = (await m.api.get('/media', {{ query: {{ kind: 'photo', limit: 5 }} }})).items[3];
          return {{ id: it.id, rel: ({master})(await m.api.get('/media/' + it.id)) }};""")
        path = server.dir / "library" / victim["rel"]
        away = server.dir / "taken-away.bin"
        check(path.is_file(), f"master file of {victim}")
        offline = api + "return (await m.api.get('/media', { query: { offline: true, limit: 500 } })).items.map((x) => x.id);"
        rescan = api + "await m.api.post('/admin/reconcile'); return true;"

        def wait_offline(ids, what):
            deadline = time.time() + 60
            while (got := b.js(offline)) != ids:
                check(time.time() < deadline, f"{what}: offline items {got}, expected {ids}")
                time.sleep(0.5)

        path.rename(away)
        try:
            b.js(rescan)
            wait_offline([victim["id"]], "the rescan marks the missing file")
            b.goto(s.url("/missing"))
            b.wait_route("/missing")
            b.wait(f"{GX} && {GX}.source.complete && {GX}.source.total === 1 && $('[data-id=\"{victim['id']}\"]')", 20, "the missing file is listed alone")
        finally:
            away.rename(path)
        b.js(rescan)
        wait_offline([], "the file is back")
        # Events order.
        ev = b.js(api + """const ids = async (order) => (await m.api.get('/events', { query: { order, limit: 500 } })).items.map((e) => e.id);
          return { asc: await ids('asc'), desc: await ids('desc') };""")
        check(len(ev["asc"]) >= 2 and ev["asc"] == ev["desc"][::-1], f"events {ev}")
        # Duplicate, then remove the copy from the library (its file stays).
        b.goto(s.url("/"))
        b.wait_route("/")
        grid_ready(b)
        before = b.js(GRID + "return G().source.total;")
        photo = b.js(api + "return (await m.api.get('/media', { query: { kind: 'photo', limit: 1 } })).items[0].id;")
        copy = b.js(api + f"return (await m.api.post('/media/{photo}/duplicate')).id;")
        check(copy and copy != photo, f"duplicate of {photo}: {copy}")
        b.goto(s.url("/"))
        b.wait_route("/")
        b.wait(f"{GX} && {GX}.source.complete && {GX}.source.total === {before + 1}", 20, "the copy is listed")
        b.wait(f"$('[data-id=\"{copy}\"]')", 20, "the copy's tile")
        copy_file = server.dir / "library" / b.js(api + f"return ({master})(await m.api.get('/media/{copy}'));")
        check(copy_file.is_file(), f"the copy's file {copy_file}")
        click_tile(b, f"$('[data-id=\"{copy}\"]')", ctrl=True)
        b.click("$('[data-action=\"media.remove\"]')")
        b.wait("topDialog()", what="remove dialog")
        b.click("byText('dialog[open] button.primary', 'Remove from library')")
        b.wait("!topDialog()")
        b.wait(f"(async () => (await fetch('/api/v1/media/{copy}')).status === 404)()", 10, "the copy left the library")
        check(copy_file.is_file(), f"removing from the library deleted {copy_file}")
        # Paste adjustments, then enhance, on one photo.
        adj = {"exposure": 0.25}
        res = b.js(api + f"return await m.api.post('/media/bulk', {{ media: [{photo}], op: 'set_adjustments', args: {{ adjustments: {json.dumps(adj)} }} }});")
        edits = b.js(api + f"return (await m.api.get('/media/{photo}')).edits;")
        check(edits and (edits.get("adjustments") or {}).get("exposure") == 0.25, f"pasted adjustments: {res} / {edits}")
        queued = b.js(api + f"return await m.api.post('/media/bulk', {{ media: [{photo}], op: 'enhance' }});")
        check(queued.get("affected") == 1, f"enhance queued: {queued}")
        b.wait(f"""(async () => {{ const m = await import('/js/core/api.js'); const e = (await m.api.get('/media/{photo}')).edits;
          return !e || !e.adjustments || e.adjustments.exposure !== 0.25; }})()""", 60, "the enhance job replaced the pasted adjustments")
        return f"{len(tree)} folders; {leaf['path']}: {leaf['count']}; events {len(ev['asc'])}; duplicate {copy} removed; enhance applied"

    s.step("import + timeline (real server)", import_and_render)
    s.step("thumbnails load or degrade (503 tolerated)", thumbnails_settle)
    s.step("viewer: info, title/rating/flag persisted", viewer_and_edits)
    s.step("viewer: video stream / fallback", video_viewer)
    s.step("flagged, hide/unhide, trash/restore", flagged_hidden_trash_views)
    s.step("bulk date shift", bulk_date_shift)
    s.step("last import", last_import)
    s.step("live refresh from /changes", live_refresh)
    s.step("folders, missing files, events order, duplicate/remove, bulk adjustments (real server)", parity_features)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--suite", choices=["mock", "real", "all"], default="all")
    ap.add_argument("--gallery", default=str(smoke.ROOT / "target" / "debug" / "gallery"))
    ap.add_argument("--port", type=int, default=0, help="devserver port (default: a free port)")
    ap.add_argument("--workdir", default=None, help="parent of the temporary directory (Firefox profile, server data)")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    tool = smoke.missing_tool(args.suite)
    if tool:
        print(f"SKIP: {tool} not found")
        return 2
    work = pathlib.Path(tempfile.mkdtemp(prefix="gallery-media-smoke-", dir=args.workdir))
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
            b.viewport(1280, 900)
            s = Suite("mock", b, f"http://localhost:{srv.server_address[1]}")
            mock_suite(s)
            suites.append(s)

    def run_real():
        with contextlib.ExitStack() as stack:
            server = GalleryServer(args.gallery, work, stub=True)
            stack.callback(server.stop)
            b = Browser(work, ca_pem=server.ca)
            stack.callback(b.close)
            b.viewport(1280, 900)
            s = Suite("real", b, server.origin)
            real_suite(s, server, args.gallery)
            suites.append(s)
        panics = [ln for ln in server.out if "panicked" in ln]
        if panics:
            suites[-1].results.append(("server did not panic", False, panics[0], 0))

    try:
        if args.suite in ("mock", "all"):
            print("media mock suite (devserver, ?mock=1)", flush=True)
            guarded("mock", run_mock)
        if args.suite in ("real", "all"):
            if not pathlib.Path(args.gallery).exists():
                print(f"SKIP real suite: {args.gallery} missing (cargo build -p gallery-server)")
            else:
                print("media real suite (gallery serve, dev stub auth, gallery import)", flush=True)
                guarded("real", run_real)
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
        print(f"  ABORTED [{name}] (see the traceback above)")
    if not suites and not aborted:
        # The requested suite could not run (a missing gallery binary): not a pass.
        print("nothing ran")
        return 2
    return 1 if failed or aborted else 0


if __name__ == "__main__":
    sys.exit(main())
