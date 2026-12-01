#!/usr/bin/env python3
"""Headless-browser smoke tests of the web client.

Drives headless Firefox through Marionette (session, virtual WebAuthn
authenticator) and WebDriver BiDi (navigation, script evaluation, console log,
real pointer/keyboard input). The BiDi console log (log.entryAdded) reports CSP
violations, uncaught errors, unhandled rejections and failed module loads as
level "error"; any error entry, and any missing-i18n-key warning, fails the step.
(No BiDi preload script is used: in Firefox 151 any preload script makes every
document log "Permission denied to access property length".)

Suites:
  mock  — web/ served by tests/web/devserver.py, ?mock=… scenarios (no backend)
  stub  — the real `gallery serve` (debug build) with dev.insecure_stub_auth
  real  — the real `gallery serve` with real authentication: setup with a passkey,
          passkeys/TOTP/recovery codes/sessions/devices/pairing, invitation with
          password + TOTP, logout/login with every factor, re-authentication

    python3 tests/web/smoke.py                       # all suites
    python3 tests/web/smoke.py --suite mock
    python3 tests/web/smoke.py --suite real --gallery target/debug/gallery

Requirements: firefox, certutil (NSS tools), openssl, python3 with websocket-client.
"""

import argparse
import base64
import contextlib
import hashlib
import hmac
import json
import os
import pathlib
import queue
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.request

import websocket  # websocket-client

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
import devserver  # noqa: E402

HELPERS = r"""
const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => Array.from(r.querySelectorAll(s));
const norm = (t) => (t || '').replace(/\s+/g, ' ').trim();
const byText = (sel, txt, r = document) => $$(sel, r).find((e) => norm(e.textContent).includes(txt));
const fill = (el, v) => {
  if (!el) throw new Error('fill: no element');
  el.value = v;
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
  return true;
};
const topDialog = () => { const d = $$('dialog[open]'); return d[d.length - 1] || null; };
const route = () => ({ state: document.documentElement.dataset.routeState, route: document.documentElement.dataset.route, path: location.pathname + location.search });
"""

FIREFOX_PREFS = {
    "browser.shell.checkDefaultBrowser": False,
    "browser.startup.homepage_override.mstone": "ignore",
    "browser.aboutwelcome.enabled": False,
    "datareporting.policy.dataSubmissionEnabled": False,
    "toolkit.telemetry.enabled": False,
    "app.update.disabledForTesting": True,
    "browser.safebrowsing.malware.enabled": False,
    "browser.safebrowsing.phishing.enabled": False,
    "network.captive-portal-service.enabled": False,
    "network.connectivity-service.enabled": False,
    "extensions.update.enabled": False,
    "remote.prefs.recommended": True,
    "dom.disable_open_during_load": False,
    # Route WebAuthn to the WebDriver virtual authenticators instead of USB/platform.
    "security.webauth.webauthn_enable_softtoken": True,
    "security.webauth.webauthn_enable_usbtoken": False,
}


class Failure(Exception):
    pass


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def totp(secret_b32, at=None, step=30, digits=6):
    key = base64.b32decode(secret_b32.upper() + "=" * (-len(secret_b32) % 8))
    counter = int((at if at is not None else time.time()) // step)
    mac = hmac.new(key, struct.pack(">Q", counter), hashlib.sha1).digest()
    off = mac[-1] & 0x0F
    code = (struct.unpack(">I", mac[off:off + 4])[0] & 0x7FFFFFFF) % (10 ** digits)
    return str(code).zfill(digits)


def fresh_totp(secret, used_steps):
    """A TOTP code for a time step not used before (waits for the next step)."""
    while True:
        step = int(time.time() // 30)
        if step not in used_steps and 30 - time.time() % 30 > 3:
            used_steps.add(step)
            return totp(secret)
        time.sleep(1)


# ----------------------------------------------------------------------------- browser

class Marionette:
    def __init__(self, port, timeout=30):
        deadline = time.time() + timeout
        while True:
            try:
                self.sock = socket.create_connection(("127.0.0.1", port), timeout=60)
                break
            except OSError:
                if time.time() > deadline:
                    raise
                time.sleep(0.2)
        self._id = 0
        self._recv()  # hello

    def _recv(self):
        buf = b""
        while b":" not in buf:
            chunk = self.sock.recv(1)
            if not chunk:
                raise Failure("marionette connection closed")
            buf += chunk
        n, rest = buf.split(b":", 1)
        n = int(n)
        while len(rest) < n:
            chunk = self.sock.recv(n - len(rest))
            if not chunk:
                raise Failure("marionette connection closed")
            rest += chunk
        return json.loads(rest)

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass

    def cmd(self, name, params=None):
        self._id += 1
        data = json.dumps([0, self._id, name, params or {}]).encode()
        self.sock.sendall(str(len(data)).encode() + b":" + data)
        while True:
            msg = self._recv()
            if msg[0] == 1 and msg[1] == self._id:
                if msg[2]:
                    raise Failure(f"marionette {name}: {msg[2]}")
                return msg[3]


class Bidi:
    def __init__(self, url):
        self.ws = websocket.create_connection(url, timeout=30, suppress_origin=True)
        # The reader blocks indefinitely; callers time out per command (send()).
        self.ws.settimeout(None)
        self._id = 0
        self._pending = {}
        self._lock = threading.Lock()
        self._dead = None  # reason the reader stopped
        self.events = queue.Queue()
        self._reader = threading.Thread(target=self._read, daemon=True)
        self._reader.start()

    def _read(self):
        while True:
            try:
                raw = self.ws.recv()
                closed = "close frame" if raw in ("", b"") else None
            except Exception as e:  # connection broken
                closed = repr(e)
            if closed:
                # websocket-client returns an empty message for a close frame.
                with self._lock:
                    self._dead = f"websocket closed: {closed}"
                    waiters = list(self._pending.values())
                    self._pending.clear()
                for q in waiters:
                    q.put({"type": "error", "error": "closed", "message": self._dead})
                return
            try:
                msg = json.loads(raw)
            except ValueError:
                print(f"bidi: ignoring non-JSON message {raw[:100]!r}", flush=True)
                continue
            if msg.get("type") == "event":
                self.events.put(msg)
            elif "id" in msg:
                with self._lock:
                    q = self._pending.pop(msg["id"], None)
                if q:
                    q.put(msg)

    def close(self):
        try:
            self.ws.close()
        except Exception:
            pass

    def send(self, method, params, timeout=60):
        with self._lock:
            if self._dead:
                raise Failure(f"bidi {method}: {self._dead}")
            self._id += 1
            mid = self._id
            q = queue.Queue()
            self._pending[mid] = q
            self.ws.send(json.dumps({"id": mid, "method": method, "params": params}))
        try:
            msg = q.get(timeout=timeout)
        except queue.Empty:
            raise Failure(f"bidi {method}: timeout")
        if msg.get("type") == "error":
            raise Failure(f"bidi {method}: {msg.get('error')}: {msg.get('message')}")
        return msg["result"]


def missing_tool(suite):
    """The first tool `suite` needs that is not on PATH, else None. Only the server
    suites (TLS: a test CA and an NSS database in the profile) need certutil and openssl;
    the mock suite needs just Firefox."""
    tools = ("firefox",) if suite == "mock" else ("firefox", "certutil", "openssl")
    return next((t for t in tools if not shutil.which(t)), None)


class JsError(Failure):
    pass


class Browser:
    def __init__(self, workdir, ca_pem=None, lang="en-US"):
        self.profile = pathlib.Path(tempfile.mkdtemp(prefix="ff-profile-", dir=workdir))
        mport, rport = free_port(), free_port()
        prefs = dict(FIREFOX_PREFS, **{"marionette.port": mport, "intl.accept_languages": lang})
        with open(self.profile / "user.js", "w") as f:
            for k, v in prefs.items():
                f.write(f"user_pref({json.dumps(k)}, {json.dumps(v)});\n")
        if ca_pem:
            subprocess.run(["certutil", "-N", "-d", f"sql:{self.profile}", "--empty-password"], check=True, capture_output=True)
            subprocess.run(["certutil", "-A", "-n", "gallery-test-ca", "-t", "C,,", "-i", str(ca_pem), "-d", f"sql:{self.profile}"], check=True, capture_output=True)
        self.m = self.bidi = None
        self.log = open(self.profile / "firefox.log", "w")
        self.proc = subprocess.Popen(
            ["firefox", "--headless", "--marionette", "--remote-debugging-port", str(rport), "--profile", str(self.profile), "--no-remote", "about:blank"],
            stdout=self.log, stderr=subprocess.STDOUT, env=dict(os.environ, MOZ_HEADLESS="1"),
        )
        try:
            self.m = Marionette(mport)
            # Marionette takes the capabilities flat (geckodriver unwraps alwaysMatch).
            sess = self.m.cmd("WebDriver:NewSession", {"webSocketUrl": True, "acceptInsecureCerts": False})
            self.bidi = Bidi(sess["capabilities"]["webSocketUrl"])
            self.bidi.send("session.subscribe", {"events": ["log.entryAdded"]})
            self.ctx = self.bidi.send("browsingContext.getTree", {})["contexts"][0]["context"]
        except BaseException:
            self.close()
            raise
        self.allowed = []  # substrings of console errors to tolerate (expected failures)

    def close(self):
        if self.m:
            try:
                self.m.cmd("WebDriver:DeleteSession")
            except Exception:
                pass
        if self.bidi:
            self.bidi.close()
        if self.m:
            self.m.close()
        self.proc.terminate()
        try:
            self.proc.wait(10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(10)
        self.log.close()

    # --- primitives ---
    def goto(self, url):
        self.bidi.send("browsingContext.navigate", {"context": self.ctx, "url": url, "wait": "complete"})

    def js(self, body, timeout=60):
        fn = "async () => { %s\n const __v = await (async () => { %s\n })(); return JSON.stringify(__v === undefined ? null : __v); }" % (HELPERS, body)
        r = self.bidi.send("script.callFunction", {"functionDeclaration": fn, "target": {"context": self.ctx}, "awaitPromise": True, "resultOwnership": "none"}, timeout=timeout)
        if r.get("type") == "exception":
            d = r.get("exceptionDetails", {})
            raise JsError(f"{d.get('text')} (in: {body.strip()[:160]})")
        return json.loads(r["result"]["value"])

    def wait(self, cond, timeout=15, what=None):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            try:
                # Objects (DOM nodes serialize to {}) count as true.
                v = self.js(f"const v = await ({cond}); return (typeof v === 'object' && v !== null) ? true : v;")
                if v:
                    return v
            except Failure as e:
                last = e
            time.sleep(0.1)
        state = None
        try:
            state = self.js("return route();")
        except Failure:
            pass
        raise Failure(f"timeout waiting for {what or cond} (route {state}; last error {last})")

    def wait_route(self, pattern, timeout=15):
        cond = f"document.documentElement.dataset.routeState === 'ready' && document.documentElement.dataset.route === {json.dumps(pattern)}"
        self.wait(cond, timeout, f"route {pattern} ready")
        return self.js("return document.querySelector('main h1') ? norm(document.querySelector('main h1').textContent) : null;")

    def element(self, expr):
        """A BiDi shared reference to the element `expr` evaluates to."""
        fn = "() => { %s\n const el = (%s); if (!el) throw new Error('no element: ' + %s); el.scrollIntoView({block: 'center'}); return el; }" % (HELPERS, expr, json.dumps(expr))
        r = self.bidi.send("script.callFunction", {"functionDeclaration": fn, "target": {"context": self.ctx}, "awaitPromise": False, "resultOwnership": "root"})
        if r.get("type") == "exception":
            raise JsError(r["exceptionDetails"].get("text"))
        return r["result"]["sharedId"]

    def click(self, expr):
        """A real (trusted) mouse click on the element `expr` evaluates to."""
        sid = self.element(expr)
        self.bidi.send("input.performActions", {"context": self.ctx, "actions": [{
            "type": "pointer", "id": "mouse", "parameters": {"pointerType": "mouse"},
            "actions": [
                {"type": "pointerMove", "x": 0, "y": 0, "origin": {"type": "element", "element": {"sharedId": sid}}},
                {"type": "pointerDown", "button": 0},
                {"type": "pointerUp", "button": 0},
            ]}]})

    def key(self, value):
        self.bidi.send("input.performActions", {"context": self.ctx, "actions": [{
            "type": "key", "id": "kbd", "actions": [{"type": "keyDown", "value": value}, {"type": "keyUp", "value": value}]}]})

    def viewport(self, width, height):
        self.bidi.send("browsingContext.setViewport", {"context": self.ctx, "viewport": {"width": width, "height": height}})

    def add_authenticator(self):
        return self.m.cmd("WebAuthn:AddVirtualAuthenticator", {
            "protocol": "ctap2", "transport": "internal", "hasResidentKey": True,
            "hasUserVerification": True, "isUserConsenting": True, "isUserVerified": True,
        })["value"]

    def credentials(self, auth_id):
        return self.m.cmd("WebAuthn:GetCredentials", {"authenticatorId": auth_id})["value"]

    # --- diagnostics ---
    def problems(self):
        """Console errors, CSP violations and uncaught errors since the last call."""
        out = []
        time.sleep(0.2)  # log events arrive asynchronously
        while True:
            try:
                ev = self.bidi.events.get_nowait()
            except queue.Empty:
                break
            p = ev.get("params", {})
            text = p.get("text") or ""
            if p.get("level") == "error" or "i18n: missing key" in text or "Content-Security-Policy" in text or "Content Security Policy" in text:
                out.append(f"console[{p.get('level')}]: {text}")
        return [p for p in out if not any(a in p for a in self.allowed)]

    def settle(self, url, path, tolerated):
        """Opens `url`, waits until route `path` is ready or shows the error panel.
        Returns (state, error_code). An error panel fails unless its code is in
        `tolerated`; its "view … failed" console entry is then the only console
        error accepted."""
        self.goto(url)
        self.wait(f"document.documentElement.dataset.route === {json.dumps(path)} && ['ready', 'error'].includes(document.documentElement.dataset.routeState)", what=f"{path} settled")
        st = self.js("return { state: document.documentElement.dataset.routeState, code: $('.error-panel') ? $('.error-panel').dataset.errorCode : null };")
        probs = self.problems()
        if st["state"] == "error":
            check(st["code"] in tolerated, f"{path}: error panel with code {st['code']!r}")
            probs = [p for p in probs if f"view {path} failed" not in p]
        check(not probs, f"{path}: " + "; ".join(probs))
        return st["state"], st["code"]


# ----------------------------------------------------------------------------- runner

class Suite:
    def __init__(self, name, browser, base):
        self.name, self.b, self.base = name, browser, base.rstrip("/")
        self.results = []

    def step(self, label, fn, *args, allow=()):
        b = self.b
        b.allowed = list(allow)
        t0 = time.time()
        try:
            note = fn(*args)
            probs = b.problems()
            if probs:
                raise Failure("; ".join(probs))
            self.results.append((label, True, note or "", time.time() - t0))
            print(f"  ok   {label}" + (f" — {note}" if note else ""), flush=True)
        except Exception as e:
            try:
                console = b.problems()
            except Exception:
                console = []
            detail = str(e) if isinstance(e, Failure) else traceback.format_exc()
            if console and not (isinstance(e, Failure) and str(e) == "; ".join(console)):
                detail += "\n       console: " + "; ".join(console)
            try:
                state = b.js("return { route: route(), dialogs: $$('dialog[open] h2').map((x) => norm(x.textContent)), toasts: $$('.toast').map((x) => norm(x.textContent)), formErrors: $$('.form-error:not([hidden])').map((x) => norm(x.textContent)), menu: !!$('.menu'), focus: document.activeElement && (document.activeElement.tagName + '.' + document.activeElement.className) };")
                detail += f"\n       page: {json.dumps(state, ensure_ascii=False)}"
            except Exception:
                pass
            self.results.append((label, False, detail, time.time() - t0))
            print(f"  FAIL {label}: {detail}", flush=True)
        finally:
            b.allowed = []

    def url(self, path):
        return self.base + path

    @property
    def failed(self):
        return [r for r in self.results if not r[1]]


def check(cond, msg):
    if not cond:
        raise Failure(msg)


# ----------------------------------------------------------------------------- mock suite

NAV_ADMIN = ["timeline", "events", "tags", "people", "map", "searches", "folders", "flagged", "lastImport", "duplicates", "trash", "missing", "upload", "settings", "admin"]
NAV_ROUTES = {
    "timeline": "/", "events": "/events", "tags": "/tags", "people": "/people", "map": "/map", "searches": "/searches",
    "folders": "/folders", "flagged": "/flagged", "lastImport": "/last-import", "duplicates": "/duplicates", "trash": "/trash",
    "missing": "/missing", "upload": "/upload",
    "settings": "/settings", "admin": "/admin",
}
OWN_ROUTES = ["/settings", "/settings/security", "/settings/sessions", "/settings/devices", "/admin/users", "/admin/jobs", "/admin/audit", "/admin/status", "/admin/import"]


def js_modules():
    mods = sorted("/" + str(p.relative_to(ROOT / "web")) for p in (ROOT / "web").rglob("*.js") if p.name != "sw.js" and not p.parts[-2:-1] == ("vendor",))
    return mods


def mock_suite(s: Suite):
    b = s.b
    auth = {}

    def boot():
        b.goto(s.url("/?mock=1"))
        h1 = b.wait_route("/")
        nav = b.js("return $$('nav#nav a[data-nav]').map((a) => a.dataset.nav);")
        check(nav == NAV_ADMIN, f"nav entries {nav}")
        check(b.js("return !!$('[data-testid=user-menu]');"), "user menu missing")
        return f"h1={h1!r}, {len(nav)} nav entries"

    def all_modules_parse():
        mods = js_modules()
        res = b.js("const mods = %s; const bad = []; for (const m of mods) { try { await import(m); } catch (e) { bad.push(m + ': ' + e); } } return { n: mods.length, bad };" % json.dumps(mods))
        check(not res["bad"], f"module errors: {res['bad']}")
        return f"{res['n']} modules imported"

    def every_nav_view():
        seen = []
        for nav_id in NAV_ADMIN:
            b.click(f"$('nav#nav a[data-nav=\"{nav_id}\"]')")
            pattern = NAV_ROUTES[nav_id]
            h1 = b.wait_route(pattern)
            check(h1, f"{pattern}: no h1")
            check(b.js(f"return $('nav#nav a[data-nav=\"{nav_id}\"]').getAttribute('aria-current') === 'page';"), f"{nav_id} not marked current")
            seen.append(h1)
        return ", ".join(seen)

    def own_views_render():
        out = []
        for path in OWN_ROUTES:
            b.goto(s.url(path))
            pattern = path
            h1 = b.wait_route(pattern)
            rows = b.js("return $$('main table.data tbody tr:not(.empty-row)').length;")
            stats = b.js("return $$('main .stat').length;")
            check(rows > 0 or stats > 0 or path == "/settings", f"{path}: no rows/stats rendered")
            out.append(f"{path}:{rows or stats}")
        return " ".join(out)

    def spa_fallback_and_not_found():
        b.goto(s.url("/no/such/page"))
        h1 = b.wait_route("*")
        check(h1 == "Page not found", f"h1 {h1!r}")

    def language_switch():
        b.goto(s.url("/settings"))
        b.wait_route("/settings")
        b.js("fill($('select[name=lang]'), 'ru'); return true;")
        b.wait("norm($('main h1').textContent) === 'Настройки' && document.documentElement.dataset.routeState === 'ready'", what="Russian heading")
        nav = b.js("return norm($('nav#nav a[data-nav=timeline]').textContent);")
        check(nav == "Лента", f"nav label {nav!r}")
        check(b.js("return document.documentElement.lang;") == "ru", "html lang")
        b.js("fill($('select[name=lang]'), 'auto'); return true;")
        b.wait("norm($('main h1').textContent) === 'Settings'", what="English again")
        return "en → ru → auto"

    def theme_switch():
        b.js("fill($('select[name=theme]'), 'dark'); return true;")
        dark = b.js("return [document.documentElement.dataset.theme, getComputedStyle(document.body).backgroundColor];")
        b.js("fill($('select[name=theme]'), 'light'); return true;")
        light = b.js("return [document.documentElement.dataset.theme, getComputedStyle(document.body).backgroundColor];")
        b.js("fill($('select[name=theme]'), 'auto'); return true;")
        check(dark[0] == "dark" and light[0] == "light" and dark[1] != light[1], f"theme {dark} {light}")
        return f"dark bg {dark[1]}, light bg {light[1]}"

    def shortcuts_dialog():
        b.js("document.body.focus(); document.dispatchEvent(new KeyboardEvent('keydown', { key: '?', bubbles: true })); return true;")
        b.wait("topDialog() && norm(topDialog().querySelector('h2').textContent) === 'Keyboard shortcuts'", what="shortcut dialog")
        b.key("\ue00c")  # Escape
        b.wait("!topDialog()", what="dialog closed by Escape")

    def phone_layout():
        b.viewport(390, 844)
        b.goto(s.url("/events"))
        b.wait_route("/events")
        vis = b.js("const t = $('.nav-toggle'); return getComputedStyle(t).display !== 'none' && $('#nav').getBoundingClientRect().right <= 0;")
        check(vis, "nav toggle not shown / nav not off-canvas on a phone")
        b.click("$('.nav-toggle')")
        b.wait("document.getElementById('app').classList.contains('shell-nav-open') && $('#nav').getBoundingClientRect().left >= 0", what="nav drawer open")
        check(b.js("return $('.nav-toggle').getAttribute('aria-expanded');") == "true", "aria-expanded")
        b.click("$('nav#nav a[data-nav=tags]')")
        b.wait_route("/tags")
        b.wait("!document.getElementById('app').classList.contains('shell-nav-open')", what="drawer closes after navigation")
        overflow = b.js("return document.documentElement.scrollWidth <= window.innerWidth + 1;")
        b.goto(s.url("/settings/sessions"))
        b.wait_route("/settings/sessions")
        overflow2 = b.js("return document.documentElement.scrollWidth <= window.innerWidth + 1;")
        b.viewport(1280, 900)
        check(overflow and overflow2, "horizontal overflow on a phone")

    def passkey_add():
        auth["id"] = b.add_authenticator()
        b.goto(s.url("/settings/security"))
        b.wait_route("/settings/security")
        b.click("$('[data-action=add-passkey]')")
        b.wait("topDialog() && topDialog().querySelector('input[name=value]')", what="name prompt")
        b.js("fill(topDialog().querySelector('input[name=value]'), 'Smoke key'); return true;")
        b.click("byText('dialog[open] button', 'OK')")
        b.wait("byText('.toast', 'Passkey added')", what="passkey added toast")
        creds = b.credentials(auth["id"])
        check(len(creds) == 1 and creds[0].get("isResidentCredential"), f"credentials {creds}")
        return f"rpId {creds[0].get('rpId')}"

    def totp_enrol():
        # The mock account has TOTP on; switch it off first, then enrol.
        b.click("byText('main button', 'Turn off authenticator app')")
        b.click("byText('dialog[open] button.primary', 'Turn off authenticator app')")
        b.wait("byText('.toast', 'Authenticator app turned off')")
        b.wait("$('[data-action=enable-totp]')")
        b.click("$('[data-action=enable-totp]')")
        b.wait("topDialog() && topDialog().querySelector('img.qr') && topDialog().querySelector('img.qr').complete && topDialog().querySelector('img.qr').naturalWidth > 0", what="QR image loaded")
        src = b.js("return topDialog().querySelector('img.qr').src;")
        check(src.startswith("blob:"), f"QR src {src}")
        b.js("fill(topDialog().querySelector('input[name=code]'), '000000'); topDialog().querySelector('form').requestSubmit(); return true;")
        b.wait("topDialog() && norm(topDialog().querySelector('.form-error').textContent) === 'The code is not correct.'", what="wrong code error")
        b.js("fill(topDialog().querySelector('input[name=code]'), '123456'); topDialog().querySelector('form').requestSubmit(); return true;")
        b.wait("!topDialog() && byText('.toast', 'Authenticator app set up')", what="TOTP enabled")

    def recovery_codes():
        b.click("$('[data-action=recovery-codes]')")
        b.wait("topDialog()")
        b.click("byText('dialog[open] button.primary', 'Generate new codes')")
        b.wait("$('[data-testid=recovery-codes]')", what="codes dialog")
        n = b.js("return $$('[data-testid=recovery-codes] li').length;")
        check(n == 10, f"{n} codes")
        b.click("byText('dialog[open] button', 'I have saved them')")
        b.wait("!topDialog()")
        return f"{n} codes"

    def pairing():
        b.goto(s.url("/settings/devices"))
        b.wait_route("/settings/devices")
        b.click("$('[data-action=pair-device]')")
        b.wait("topDialog() && $('[data-action=create-pairing]')")
        b.click("$('[data-action=create-pairing]')")
        b.wait("topDialog().querySelector('img.qr') && topDialog().querySelector('img.qr').naturalWidth > 0", what="pairing QR")
        code = b.js("return norm($('[data-testid=pairing-code]').textContent);")
        clock = b.js("return norm($('[data-testid=pairing-countdown]').textContent);")
        check(clock.startswith("4:") or clock.startswith("5:"), f"countdown {clock!r}")
        b.key("\ue00c")
        b.wait("!topDialog()")
        # What a device may do: full control only over what its own uploads created.
        text = b.js("return norm($('[data-testid=devices-explain]').textContent);")
        check("only over the items its own uploads created" in text and "its own album tags and its own favourite" in text, f"devices text {text!r}")
        scopes = b.js("return $$('[data-testid=device-scopes] dt').map((x) => norm(x.textContent));")
        check(scopes == ["Upload", "Sync", "People", "Library"], f"scopes {scopes}")
        return f"code {code}, countdown {clock}; scopes {scopes}"

    def admin_invite():
        b.goto(s.url("/admin/users"))
        b.wait_route("/admin/users")
        b.click("$('[data-action=invite-user]')")
        b.wait("topDialog() && $('form[data-form=invite-user]')")
        b.js("const f = $('form[data-form=invite-user]'); fill(f.username, 'ivan'); fill(f.display_name, 'Иван'); fill(f.role, 'editor'); f.requestSubmit(); return true;")
        b.wait("$('[data-testid=invitation-token]')", what="invitation token")
        tok = b.js("return norm($('[data-testid=invitation-token]').textContent);")
        b.click("byText('dialog[open] button', 'Done')")
        b.wait("!topDialog()")
        return f"token {tok}"

    def admin_row_menu():
        b.click("$('main table.data tbody tr button[aria-haspopup=menu]')")
        b.wait("$('.menu [role=menuitem]')", what="row menu")
        items = b.js("return $$('.menu [role=menuitem]').map((e) => norm(e.textContent));")
        b.key("\ue00c")
        b.wait("!$('.menu')", what="menu closed by Escape")
        check(any("Disable" in i for i in items), f"menu {items}")
        return ", ".join(items)

    def jobs_filter():
        b.goto(s.url("/admin/jobs"))
        b.wait_route("/admin/jobs")
        b.js("fill($('select[name=state]'), 'failed'); return true;")
        b.wait("location.search === '?state=failed' && document.documentElement.dataset.routeState === 'ready'", what="filter in URL")
        # Retry a failed job (POST /admin/jobs/{id}/retry): its row shows it queued.
        b.wait("$('[data-testid=jobs-list]').dataset.loaded === 'failed|' && $('[data-action=job-retry]')", what="Retry button on the failed job")
        jid = b.js("return $('[data-action=job-retry]').dataset.jobId;")
        b.click("$('[data-action=job-retry]')")
        b.wait(f"byText('.toast', 'Job {jid} queued again') && $('main tbody tr[data-key=\"{jid}\"] [data-action=job-cancel]')", what="retried → queued (now cancellable)")
        b.click(f"$('main tbody tr[data-key=\"{jid}\"] [data-action=job-cancel]')")
        b.wait(f"byText('.toast', 'Job {jid} cancelled')", what="cancelled")
        b.click("$('[data-action=reconcile]')")
        b.wait("byText('.toast', 'Library rescan queued')", what="rescan queued")
        return f"job {jid}: retry → cancel; rescan library"

    def admin_status_and_import():
        b.goto(s.url("/admin/status"))
        b.wait_route("/admin/status")
        b.wait("$('[data-testid=status-faces]')", what="faces card")
        models = b.js("return [norm($('[data-testid=faces-detector]').textContent), norm($('[data-testid=faces-recognizer]').textContent)];")
        check(models == ["yunet-2023mar", "sface-2021dec"], f"loaded models {models}")
        b.goto(s.url("/admin/import"))
        b.wait_route("/admin/import")
        rep_text = b.js("return norm($('[data-testid=import-report] .import-summary').textContent);")
        check("photos: 22812 imported" in rep_text, f"summary {rep_text!r}")
        b.goto(s.url("/admin/import?mock=1&mock_import=none"))
        b.wait_route("/admin/import")
        none = b.js("return norm($('[data-testid=import-none]').textContent);")
        check("No Shotwell import has run" in none, f"404 → {none!r}")
        b.goto(s.url("/admin/status?mock=1"))
        b.wait_route("/admin/status")
        return f"models {models}; report {rep_text[:40]!r}; 404 → no import"

    def reauth_flow():
        b.goto(s.url("/settings/devices?mock=1&mock_reauth=1"))
        b.wait_route("/settings/devices")
        b.click("$('[data-action=pair-device]')")
        b.click("$('[data-action=create-pairing]')")
        b.wait("byText('dialog[open] h2', 'Confirm it is you')", what="re-auth dialog")
        locked = b.js("return topDialog().querySelector('input[name=username]').readOnly && topDialog().querySelector('input[name=username]').value;")
        check(locked == "anna", f"username field {locked!r}")
        b.js("const f = topDialog().querySelector('form[data-form=password-login]'); fill(f.password, 'correct horse battery staple'); f.requestSubmit(); return true;")
        b.wait("topDialog().querySelector('input[name=code]')", what="second factor")
        b.js("const f = topDialog().querySelector('form'); fill(f.code, '123456'); f.requestSubmit(); return true;")
        b.wait("topDialog() && topDialog().querySelector('img.qr') && $$('dialog[open]').length === 1", what="pairing QR after re-auth")
        b.key("\ue00c")
        b.wait("!topDialog()")

    def anon_login_password():
        b.goto(s.url("/?mock=anon"))
        b.wait_route("/login")
        b.goto(s.url("/settings"))
        b.wait_route("/login")
        check(b.js("return location.search;") == "?next=%2Fsettings", "next param")
        b.js("const f = $('form[data-form=password-login]'); fill(f.username, 'anna'); fill(f.password, 'pw'); f.requestSubmit(); return true;")
        b.wait("$('input[name=code]')", what="TOTP step")
        b.js("const f = $('input[name=code]').form; fill(f.code, '000000'); f.requestSubmit(); return true;")
        b.wait("$('.form-error:not([hidden])') && norm($('.form-error:not([hidden])').textContent) === 'The code is not correct.'", what="wrong TOTP error")
        b.click("byText('button', 'Use a recovery code instead')")
        b.wait("$('label') && byText('label', 'Recovery code')")
        b.js("const f = $('input[name=code]').form; fill(f.code, 'MOCK-0001-CODE'); f.requestSubmit(); return true;")
        b.wait_route("/settings")
        return "password → wrong TOTP → recovery code → /settings"

    def logout():
        b.click("$('[data-testid=user-menu]')")
        b.click("byText('.menu [role=menuitem]', 'Sign out')")
        b.wait_route("/login")

    def anon_login_passkey():
        b.click("$('[data-action=passkey-login]')")
        b.wait_route("/")

    def open_redirect_guard():
        b.goto(s.url("/?mock=anon"))
        b.wait_route("/login")
        b.goto(s.url("/login?next=%2F.%2F%2Fexample.org%2Fx"))
        b.wait_route("/login")
        b.js("const f = $('form[data-form=password-login]'); fill(f.username, 'anna'); fill(f.password, 'pw'); f.requestSubmit(); return true;")
        b.wait("$('input[name=code]')", what="TOTP step")
        b.js("const f = $('input[name=code]').form; fill(f.code, '123456'); f.requestSubmit(); return true;")
        b.wait_route("/")
        where = b.js("return location.href;")
        check(where.startswith(s.base + "/"), f"left the origin: {where}")
        return f"next=/.//example.org → {where[len(s.base):]}"

    def skip_link_keeps_view():
        b.goto(s.url("/settings"))
        b.wait_route("/settings")
        b.js("fill($('input[name=display_name]'), 'typed but not saved'); return true;")
        b.js("$('.skip-link').focus(); return true;")  # visible only when focused
        b.click("$('.skip-link')")
        time.sleep(0.5)
        v = b.js("return [location.hash, $('input[name=display_name]').value];")
        check(v == ["#main", "typed but not saved"], f"view re-rendered on #main: {v}")

    def back_restores_scroll():
        b.viewport(390, 700)
        try:
            b.goto(s.url("/?mock=1"))
            b.wait_route("/")
            b.goto(s.url("/settings/security"))
            b.wait_route("/settings/security")
            b.js("window.scrollTo(0, 400); return true;")
            b.wait("window.scrollY >= 390", what="scrolled")
            b.js("$('a[href=\"/settings/devices\"]').click(); return true;")
            b.wait_route("/settings/devices")
            check(b.js("return window.scrollY;") == 0, "new view did not start at the top")
            b.js("history.back(); return true;")
            b.wait_route("/settings/security")
            y = b.wait("window.scrollY >= 390 && window.scrollY", what="scroll restored")
            return f"scrollY {y} restored"
        finally:
            b.viewport(1280, 900)

    def setup_passkey():
        b.goto(s.url("/?mock=setup"))
        b.wait_route("/setup")
        b.js("const f = $('form[data-form=setup-begin]'); fill(f.setup_token, 'K7Q2-M9XD-4TPA-W3ZR'); fill(f.username, 'anna'); fill(f.display_name, 'Анна'); return true;")
        b.click("$('form[data-form=setup-begin] button[type=submit]')")
        b.wait_route("/settings/security")
        check(b.js("return !!$('.notice-success');"), "welcome notice")

    def setup_password():
        b.goto(s.url("/?mock=setup"))
        b.wait_route("/setup")
        b.js("const f = $('form[data-form=setup-begin]'); fill(f.setup_token, 'tok'); fill(f.username, 'anna'); fill(f.display_name, 'A'); f.querySelector('input[value=password]').checked = true; f.requestSubmit(); return true;")
        b.wait("$('form[data-form=setup-password] img.qr') && $('form[data-form=setup-password] img.qr').naturalWidth > 0", what="TOTP QR")
        b.js("const f = $('form[data-form=setup-password]'); fill(f.password, 'correct horse battery'); fill(f.confirm, 'correct horse battery'); fill(f.totp_code, '123456'); f.requestSubmit(); return true;")
        b.wait_route("/settings/security")

    def no_hidden_items(role):
        # Hidden items exist only for administrators: no "Hidden items" link, no /hidden
        # route, no hide/unhide bulk actions.
        b.wait("$('.library-flagged')", what=f"timeline tools ({role})")
        check(not b.js("return !!$('.library-hidden-link');"), f"{role} sees the Hidden items link")
        actions = b.js("return (await import('/js/media/extensions.js')).listBulkActions().filter((a) => ['media.hide', 'media.unhide'].includes(a.id)).map((a) => a.role ?? null);")
        check(actions == ["admin", "admin"], f"hide/unhide bulk actions are not admin-only: {actions}")
        b.goto(s.url("/hidden"))
        return b.wait_route("/forbidden")

    def viewer_role():
        b.goto(s.url("/?mock=viewer"))
        b.wait_route("/")
        nav = b.js("return $$('nav#nav a[data-nav]').map((a) => a.dataset.nav);")
        check("admin" not in nav and "upload" not in nav and "missing" not in nav and "folders" in nav, f"viewer nav {nav}")
        hidden = no_hidden_items("viewer")
        b.goto(s.url("/admin/users"))
        h1 = b.wait_route("/forbidden")
        return f"{len(nav)} nav entries; /admin → {h1!r}; /hidden → {hidden!r}"

    def editor_role():
        b.goto(s.url("/?mock=editor"))
        b.wait_route("/")
        nav = b.js("return $$('nav#nav a[data-nav]').map((a) => a.dataset.nav);")
        check("upload" in nav and "admin" not in nav, f"not an editor's sidebar: {nav}")
        hidden = no_hidden_items("editor")
        b.goto(s.url("/?mock=1"))
        b.wait_route("/")
        b.wait("$('.library-hidden-link')", what="the admin's Hidden items link")
        return f"/hidden → {hidden!r}; the admin keeps the link"

    def leave_mock():
        b.goto(s.url("/?mock=0"))

    s.step("boot (mock admin)", boot)
    s.step("every JS module imports (syntax + resolution)", all_modules_parse)
    s.step("every navigation entry renders", every_nav_view)
    s.step("own views render with data", own_views_render)
    s.step("unknown path → not-found view", spa_fallback_and_not_found)
    s.step("language switch en/ru", language_switch)
    s.step("theme switch", theme_switch)
    s.step("shortcut help dialog + Escape", shortcuts_dialog)
    s.step("phone layout + nav drawer", phone_layout)
    s.step("add passkey (virtual authenticator)", passkey_add)
    s.step("TOTP enrolment (QR via blob:)", totp_enrol, allow=("ApiError",))
    s.step("recovery codes", recovery_codes)
    s.step("device pairing QR + countdown", pairing)
    s.step("admin invite user", admin_invite)
    s.step("admin row menu", admin_row_menu)
    s.step("jobs: filter in the URL, retry / cancel, rescan library", jobs_filter)
    s.step("status: loaded face models; Shotwell import report (and none)", admin_status_and_import)
    s.step("recent re-auth prompt + retry", reauth_flow)
    s.step("login: password → TOTP/recovery", anon_login_password, allow=("ApiError",))
    s.step("logout", logout)
    s.step("login: passkey", anon_login_passkey)
    s.step("login ?next= cannot leave the origin", open_redirect_guard)
    s.step("skip link (#main) does not re-render the view", skip_link_keeps_view)
    s.step("Back restores the scroll position", back_restores_scroll)
    s.step("first-run setup with passkey", setup_passkey)
    s.step("first-run setup with password + TOTP", setup_password)
    s.step("viewer role gating", viewer_role)
    s.step("editor role: no hidden items", editor_role)
    s.step("leave mock mode", leave_mock)


# ----------------------------------------------------------------------------- real server

def make_certs(d: pathlib.Path):
    def run(*args):
        subprocess.run(args, check=True, capture_output=True, cwd=d)
    run("openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes",
        "-keyout", "ca.key", "-out", "ca.pem", "-days", "2", "-subj", "/CN=gallery smoke test CA",
        "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign,cRLSign")
    run("openssl", "req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes",
        "-keyout", "key.pem", "-out", "leaf.csr", "-subj", "/CN=localhost")
    (d / "ext.cnf").write_text("subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=serverAuth\n")
    run("openssl", "x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
        "-out", "cert.pem", "-days", "2", "-extfile", "ext.cnf")
    return d / "ca.pem", d / "cert.pem", d / "key.pem"


class GalleryServer:
    def __init__(self, binary, workdir, stub, reauth_minutes=10):
        self.dir = pathlib.Path(tempfile.mkdtemp(prefix="gallery-", dir=workdir))
        for sub in ("data", "cache", "trash", "library", "certs"):
            (self.dir / sub).mkdir()
        self.ca, cert, key = make_certs(self.dir / "certs")
        self.port = free_port()
        self.origin = f"https://localhost:{self.port}"
        cfg = f"""
public_url = "{self.origin}"
listen = "127.0.0.1:{self.port}"
[tls]
mode = "files"
cert = "{cert}"
key = "{key}"
[paths]
data_dir = "{self.dir / 'data'}"
cache_dir = "{self.dir / 'cache'}"
trash_dir = "{self.dir / 'trash'}"
[library]
roots = ["{self.dir / 'library'}"]
default_timezone = "Europe/Moscow"
[auth]
reauth_minutes = {reauth_minutes}
[dev]
insecure_stub_auth = {'true' if stub else 'false'}
weak_password_hashing = true
"""
        (self.dir / "gallery.toml").write_text(cfg)
        self.out = []
        self._stdout_token = None
        # A new session has no controlling terminal: the server then writes the
        # first-run setup token to <data_dir>/setup-token instead of /dev/tty.
        self.proc = subprocess.Popen([str(binary), "--config", str(self.dir / "gallery.toml"), "serve"],
                                     stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                                     start_new_session=True,
                                     env=dict(os.environ, RUST_LOG="warn", NO_COLOR="1"))
        self._pump_thread = threading.Thread(target=self._pump, daemon=True)
        self._pump_thread.start()
        try:
            self._wait_ready()
        except BaseException:
            self.stop()
            raise

    @property
    def token(self):
        """The first-run setup token: from <data_dir>/setup-token (its last non-empty
        line), or printed on stdout by servers that print it there."""
        f = self.dir / "data" / "setup-token"
        try:
            lines = [ln.strip() for ln in f.read_text().splitlines() if ln.strip()]
            if lines:
                return lines[-1]
        except OSError:
            pass
        return self._stdout_token

    def _pump(self):
        expect_token = False
        for line in self.proc.stdout:
            self.out.append(line.rstrip("\n"))
            if "one-time setup token" in line and "in this file" not in line:
                expect_token = True
            elif expect_token and line.strip():
                self._stdout_token = line.strip()
                expect_token = False

    def _wait_ready(self):
        ctx = ssl.create_default_context(cafile=str(self.ca))
        deadline = time.time() + 60
        while time.time() < deadline:
            if self.proc.poll() is not None:
                raise Failure("gallery serve exited:\n" + "\n".join(self.out[-30:]))
            try:
                with urllib.request.urlopen(self.origin + "/api/v1/health", context=ctx, timeout=2) as r:
                    if r.status == 200:
                        return
            except Exception:
                time.sleep(0.3)
        raise Failure("gallery serve did not become ready:\n" + "\n".join(self.out[-30:]))

    def stop(self):
        self.proc.terminate()
        try:
            self.proc.wait(10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(10)
        # Read the last lines (a panic during shutdown must not be missed).
        self._pump_thread.join(timeout=5)


def stub_suite(s: Suite):
    b = s.b
    outcomes = {}

    def boot():
        b.goto(s.url("/"))
        h1 = b.wait_route("/")
        user = b.js("return norm($('[data-testid=user-menu]').textContent);")
        return f"h1={h1!r}, user {user!r}"

    def every_route():
        # Tolerated server-side gaps: routes still answering 501, and the account
        # routes the dev stub cannot serve (its principal has no user row → 404).
        stub_no_account = {"/settings", "/settings/security"}
        for path in ["/", "/events", "/tags", "/people", "/map", "/searches", "/flagged", "/last-import", "/duplicates", "/trash", "/upload"] + OWN_ROUTES:
            tolerated = {"not_implemented"} | ({"not_found"} if path in stub_no_account else set())
            outcomes[path] = b.settle(s.url(path), path, tolerated)
        bad = {p: code for p, (state, code) in outcomes.items() if state != "ready"}
        return "all ready" if not bad else "server-side gaps: " + ", ".join(f"{p} ({c})" for p, c in bad.items())

    def service_worker():
        b.goto(s.url("/"))
        b.wait_route("/")
        b.wait("navigator.serviceWorker.ready.then(() => true)", timeout=20, what="service worker ready")
        # The page hands the worker its already-loaded module graph (offline start).
        need = ["/index.html", "/app.js", "/css/app.css", "/js/core/router.js", "/js/core/api.js", "/js/shell.js", "/js/routes.js", "/js/i18n/ru.js"]
        cached = "(async () => { const out = []; for (const k of await caches.keys()) { const c = await caches.open(k); for (const r of await c.keys()) out.push(new URL(r.url).pathname); } return out; })()"
        b.wait(f"{cached}.then((keys) => {json.dumps(need)}.every((p) => keys.includes(p)))", timeout=20, what="module graph precached")
        b.goto(s.url("/settings/sessions"))
        b.wait_route("/settings/sessions")
        keys = b.js(f"return await {cached};")
        check(not any(k.startswith("/api/") or k.startswith("/mock/") for k in keys), f"cached {keys}")
        return f"{len(keys)} shell entries cached (module graph included), nothing under /api"

    s.step("boot against gallery serve (dev stub)", boot)
    s.step("every route settles", every_route)
    s.step("service worker caches only the shell", service_worker)



def real_suite(s: Suite, server: GalleryServer):
    b = s.b
    st = {"totp_steps": set()}

    def setup_admin_passkey():
        st["auth"] = b.add_authenticator()
        b.goto(s.url("/"))
        b.wait_route("/setup")
        check(server.token, "no setup token printed:\n" + "\n".join(server.out[-20:]))
        b.js("const f = $('form[data-form=setup-begin]'); fill(f.setup_token, %s); fill(f.username, 'admin'); fill(f.display_name, 'Админ'); return true;" % json.dumps(server.token))
        b.click("$('form[data-form=setup-begin] button[type=submit]')")
        b.wait_route("/settings/security", timeout=30)
        user = b.js("return norm($('[data-testid=user-menu]').textContent);")
        return f"logged in as {user!r}"

    def account_views():
        out = []
        for path in OWN_ROUTES:
            # Only routes the server still answers with 501 may show the error panel.
            state, code = b.settle(s.url(path), path, {"not_implemented"})
            out.append(f"{path}:{state}" + (f"({code})" if code else ""))
        return " ".join(out)

    def add_passkey(name):
        b.goto(s.url("/settings/security"))
        b.wait_route("/settings/security")
        b.click("$('[data-action=add-passkey]')")
        b.wait("topDialog() && topDialog().querySelector('input[name=value]')")
        b.js("fill(topDialog().querySelector('input[name=value]'), %s); return true;" % json.dumps(name))
        b.click("byText('dialog[open] button', 'OK')")
        b.wait("byText('.toast', 'Passkey added') || byText('.toast', 'already registered')", timeout=20, what="passkey result")
        msg = b.js("return norm($('.toast').textContent);")
        b.js("$$('.toast').forEach((t) => t.remove()); return true;")
        return msg

    def same_authenticator_excluded():
        # The server lists existing credentials in excludeCredentials.
        msg = add_passkey("Same key again")
        check("already registered" in msg, f"toast {msg!r}")
        return msg

    def add_second_passkey():
        # Firefox picks between several virtual authenticators unpredictably, so
        # exactly one exists at any time: swap in a new "device".
        b.m.cmd("WebAuthn:RemoveVirtualAuthenticator", {"authenticatorId": st["auth"]})
        st["auth"] = b.add_authenticator()
        msg = add_passkey("Second key")
        check(msg == "Passkey added", f"toast {msg!r}")
        b.goto(s.url("/settings/security"))
        b.wait_route("/settings/security")
        rows = b.js("return $$('main table.data tbody tr:not(.empty-row)').length;")
        check(rows == 2, f"{rows} passkey rows")
        return f"{rows} passkeys listed"

    def remove_passkey():
        # Remove the setup passkey (its authenticator is gone); the "Second key"
        # credential on the current authenticator serves the later logins.
        b.click("$$('main tbody tr').find((r) => !norm(r.textContent).includes('Second key')).querySelector('button.danger')")
        b.wait("byText('dialog[open] h2', 'Remove passkey')")
        b.click("topDialog().querySelector('button.primary')")
        b.wait("byText('.toast', 'Passkey removed')", timeout=20, what="removed toast")
        b.wait("$$('main table.data tbody tr:not(.empty-row)').length === 1", what="one passkey left")

    def enable_totp():
        b.click("$('[data-action=enable-totp]')")
        b.wait("topDialog() && topDialog().querySelector('img.qr') && topDialog().querySelector('img.qr').naturalWidth > 0", what="TOTP QR rendered")
        secret = b.js("return norm($('[data-testid=totp-secret]').textContent);")
        st["admin_totp"] = secret
        code = fresh_totp(secret, st["totp_steps"])
        b.js("fill(topDialog().querySelector('input[name=code]'), %s); topDialog().querySelector('form').requestSubmit(); return true;" % json.dumps(code))
        b.wait("!topDialog() && byText('.toast', 'Authenticator app set up')", timeout=20, what="TOTP confirmed")

    def recovery_codes():
        b.click("$('[data-action=recovery-codes]')")
        b.wait("topDialog()")
        primary = b.js("return topDialog().querySelector('button.primary') && norm(topDialog().querySelector('button.primary').textContent);")
        if primary and primary != "I have saved them":
            b.click("topDialog().querySelector('button.primary')")
        b.wait("$('[data-testid=recovery-codes]')", timeout=20, what="codes")
        st["codes"] = b.js("return $$('[data-testid=recovery-codes] li').map((e) => norm(e.textContent));")
        b.click("byText('dialog[open] button', 'I have saved them')")
        b.wait("!topDialog()")
        return f"{len(st['codes'])} codes"

    def set_admin_password():
        b.js("const f = $('form[data-form=password]'); fill(f.new_password, 'admin password 123'); fill(f.confirm, 'admin password 123'); f.requestSubmit(); return true;")
        b.wait("byText('.toast', 'Password saved')", timeout=20, what="password saved")

    def sessions():
        b.goto(s.url("/settings/sessions"))
        b.wait_route("/settings/sessions")
        cur = b.js("return $$('main tbody tr').filter((r) => byText('.badge', 'this browser', r)).length;")
        check(cur == 1, f"{cur} current sessions")

    def pairing():
        b.goto(s.url("/settings/devices"))
        b.wait_route("/settings/devices")
        b.click("$('[data-action=pair-device]')")
        b.click("$('[data-action=create-pairing]')")
        b.wait("topDialog() && topDialog().querySelector('img.qr') && topDialog().querySelector('img.qr').naturalWidth > 0", timeout=20, what="pairing QR")
        code = b.js("return norm($('[data-testid=pairing-code]').textContent).replace(/ /g, '');")
        clock = b.js("return norm($('[data-testid=pairing-countdown]').textContent);")
        b.key("\ue00c")
        b.wait("!topDialog()")
        check(len(code) == 26, f"code {code!r}")
        return f"code {code[:6]}…, countdown {clock}"

    def invite():
        b.goto(s.url("/admin/users"))
        b.wait_route("/admin/users")
        b.click("$('[data-action=invite-user]')")
        b.wait("$('form[data-form=invite-user]')")
        b.js("const f = $('form[data-form=invite-user]'); fill(f.username, 'ivan'); fill(f.display_name, 'Иван'); fill(f.role, 'viewer'); f.requestSubmit(); return true;")
        b.wait("$('[data-testid=invitation-token]')", timeout=20, what="invitation token")
        st["invite"] = b.js("return norm($('[data-testid=invitation-token]').textContent);")
        b.click("byText('dialog[open] button', 'Done')")
        b.wait("!topDialog() && $$('main tbody tr').length === 2", what="two users listed")

    def row_menu(username, item):
        b.click(f"byText('main tbody tr', {json.dumps(username)}).querySelector('button[aria-haspopup=menu]')")
        b.wait("$('.menu [role=menuitem]')", what="row menu")
        b.click(f"byText('.menu [role=menuitem]', {json.dumps(item)})")

    def admin_role_and_disable():
        row_menu("ivan", "Make Editor")
        b.wait("byText('dialog[open] h2', 'Change role')")
        b.click("topDialog().querySelector('button.primary')")
        b.wait("byText('.toast', 'Role changed')", timeout=20, what="role changed")
        b.wait("norm(byText('main tbody tr', 'ivan').textContent).includes('Editor')", what="row shows Editor")
        row_menu("ivan", "Disable")
        b.wait("byText('dialog[open] h2', 'Disable')")
        b.click("topDialog().querySelector('button.primary')")
        b.wait("norm(byText('main tbody tr', 'ivan').textContent).includes('disabled')", timeout=20, what="row shows disabled")
        row_menu("ivan", "Enable")
        b.wait("!norm(byText('main tbody tr', 'ivan').textContent).includes('disabled')", timeout=20, what="row enabled again")
        row_menu("ivan", "Make Viewer")
        b.click("topDialog().querySelector('button.primary')")
        b.wait("norm(byText('main tbody tr', 'ivan').textContent).includes('Viewer')", timeout=20, what="row shows Viewer")
        return "viewer → editor, disable, enable, → viewer"

    def admin_tabs():
        out = []
        for path in ["/admin/jobs", "/admin/audit", "/admin/status", "/admin/import"]:
            state, code = b.settle(s.url(path), path, {"not_implemented"})
            out.append(f"{path}:{state}" + (f"({code})" if code else ""))
        # A fresh server has run no Shotwell import: 404 → the page says so.
        b.goto(s.url("/admin/import"))
        b.wait_route("/admin/import")
        check(b.js("return !!$('[data-testid=import-none]');"), "import report page without an import")
        # Rescan library (POST /admin/reconcile) queues a reconcile job.
        b.goto(s.url("/admin/jobs"))
        b.wait_route("/admin/jobs")
        b.click("$('[data-action=reconcile]')")
        b.wait("byText('.toast', 'Library rescan queued')", 20, "rescan queued")
        job = b.js("return norm(byText('.toast', 'Library rescan queued').textContent);")
        out.append(job)
        rows = None
        if "/admin/audit:ready" in out:
            b.goto(s.url("/admin/audit"))
            b.wait_route("/admin/audit")
            rows = b.js("return $$('main tbody tr:not(.empty-row)').length;")
        return " ".join(out) + (f"; audit rows {rows}" if rows is not None else "")

    def logout():
        b.click("$('[data-testid=user-menu]')")
        b.click("byText('.menu [role=menuitem]', 'Sign out')")
        b.wait_route("/login")
        paths = b.js("const out = []; for (const k of await caches.keys()) { const c = await caches.open(k); for (const r of await c.keys()) out.push(new URL(r.url).pathname); } return out;")
        check(not any(p.startswith("/api/") for p in paths), f"API responses cached: {paths}")
        return f"{len(paths)} shell entries re-cached by the login page, none under /api"

    def redeem_invitation_password():
        b.goto(s.url("/invite"))
        b.wait_route("/invite")
        b.js("const f = $('form[data-form=setup-begin]'); fill(f.setup_token, %s); fill(f.display_name, 'Иван'); f.querySelector('input[value=password]').checked = true; f.requestSubmit(); return true;" % json.dumps(st["invite"]))
        b.wait("$('form[data-form=setup-password] img.qr') && $('form[data-form=setup-password] img.qr').naturalWidth > 0", timeout=20, what="invite TOTP QR")
        secret = b.js("return norm($('form[data-form=setup-password] code.secret').textContent);")
        st["ivan_totp"] = secret
        code = fresh_totp(secret, st["totp_steps"])
        b.js("const f = $('form[data-form=setup-password]'); fill(f.password, 'ivan password 123'); fill(f.confirm, 'ivan password 123'); fill(f.totp_code, %s); f.requestSubmit(); return true;" % json.dumps(code))
        b.wait_route("/settings/security", timeout=30)
        nav = b.js("return $$('nav#nav a[data-nav]').map((a) => a.dataset.nav);")
        check("admin" not in nav and "upload" not in nav and "missing" not in nav and "folders" in nav, f"viewer nav {nav}")
        return "ivan (viewer) logged in"

    def login_password_totp():
        logout()
        b.js("const f = $('form[data-form=password-login]'); fill(f.username, 'ivan'); fill(f.password, 'ivan password 123'); f.requestSubmit(); return true;")
        b.wait("$('input[name=code]')", timeout=20, what="second factor")
        code = fresh_totp(st["ivan_totp"], st["totp_steps"])
        b.js("const f = $('input[name=code]').form; fill(f.code, %s); f.requestSubmit(); return true;" % json.dumps(code))
        b.wait_route("/", timeout=20)

    def login_wrong_password():
        logout()
        b.js("const f = $('form[data-form=password-login]'); fill(f.username, 'ivan'); fill(f.password, 'wrong password!!'); f.requestSubmit(); return true;")
        b.wait("$('.form-error:not([hidden])')", timeout=20, what="error shown")
        return b.js("return norm($('.form-error:not([hidden])').textContent);")

    def login_passkey():
        b.goto(s.url("/login"))
        b.wait_route("/login")
        b.click("$('[data-action=passkey-login]')")
        b.wait_route("/", timeout=20)
        return b.js("return norm($('[data-testid=user-menu]').textContent);")

    def login_password_recovery():
        logout()
        b.js("const f = $('form[data-form=password-login]'); fill(f.username, 'admin'); fill(f.password, 'admin password 123'); f.requestSubmit(); return true;")
        b.wait("$('input[name=code]')", timeout=20, what="second factor")
        b.click("byText('button', 'Use a recovery code instead')")
        b.wait("byText('label', 'Recovery code')")
        b.js("const f = $('input[name=code]').form; fill(f.code, %s); f.requestSubmit(); return true;" % json.dumps(st["codes"][0]))
        b.wait_route("/", timeout=20)

    def login_password_second_passkey():
        logout()
        b.js("const f = $('form[data-form=password-login]'); fill(f.username, 'admin'); fill(f.password, 'admin password 123'); f.requestSubmit(); return true;")
        b.wait("byText('button', 'Use a passkey')", timeout=20, what="passkey second factor offered")
        b.click("byText('button', 'Use a passkey')")
        b.wait_route("/", timeout=20)

    s.step("first-run setup with a passkey", setup_admin_passkey)
    s.step("account + admin views render", account_views)
    s.step("re-registering the same authenticator is refused", same_authenticator_excluded, allow=("Error: exists",))
    s.step("add a second passkey (second authenticator)", add_second_passkey)
    s.step("remove a passkey", remove_passkey)
    s.step("enable TOTP (QR from server SVG)", enable_totp)
    s.step("generate recovery codes", recovery_codes)
    s.step("set a password", set_admin_password)
    s.step("sessions list marks this browser", sessions)
    s.step("device pairing QR", pairing)
    s.step("admin: invite a viewer", invite)
    s.step("admin: change role, disable, enable", admin_role_and_disable)
    s.step("admin: jobs/audit/status", admin_tabs)
    s.step("logout clears caches", logout)
    s.step("redeem invitation (password + TOTP)", redeem_invitation_password)
    s.step("login: password + TOTP", login_password_totp)
    s.step("login: wrong password shows error", login_wrong_password, allow=("ApiError",))
    s.step("login: passkey (admin)", login_passkey)
    s.step("login: password + recovery code", login_password_recovery)
    s.step("login: password + passkey as second factor", login_password_second_passkey)


def reauth_suite(s: Suite, server: GalleryServer):
    """auth.reauth_minutes = 1: after 65 s a recent-re-auth route prompts."""
    b = s.b

    def setup():
        check(server.token, "no setup token printed:\n" + "\n".join(server.out[-20:]))
        b.add_authenticator()
        b.goto(s.url("/"))
        b.wait_route("/setup")
        b.js("const f = $('form[data-form=setup-begin]'); fill(f.setup_token, %s); fill(f.username, 'admin'); fill(f.display_name, 'Admin'); return true;" % json.dumps(server.token))
        b.click("$('form[data-form=setup-begin] button[type=submit]')")
        b.wait_route("/settings/security", timeout=30)

    def reauth_after_expiry():
        wait = 65
        time.sleep(wait)
        b.goto(s.url("/settings/devices"))
        b.wait_route("/settings/devices")
        b.click("$('[data-action=pair-device]')")
        b.click("$('[data-action=create-pairing]')")
        b.wait("byText('dialog[open] h2', 'Confirm it is you')", timeout=20, what="re-auth dialog")
        b.click("topDialog().querySelector('[data-action=passkey-login]')")
        b.wait("topDialog() && topDialog().querySelector('img.qr') && $$('dialog[open]').length === 1", timeout=20, what="QR after re-auth")
        b.key("\ue00c")
        b.wait("!topDialog()")
        return f"prompted after {wait}s idle; passkey re-auth; request retried"

    s.step("setup (auth.reauth_minutes = 1)", setup)
    s.step("recent re-auth prompt + passkey + retry", reauth_after_expiry)


# ----------------------------------------------------------------------------- main

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--suite", choices=["mock", "stub", "real", "all"], default="all")
    ap.add_argument("--gallery", default=str(ROOT / "target" / "debug" / "gallery"), help="debug build of the gallery binary")
    ap.add_argument("--no-slow", action="store_true", help="skip the 65-second re-auth expiry test")
    ap.add_argument("--keep", action="store_true", help="keep the temporary directory")
    args = ap.parse_args()

    tool = missing_tool(args.suite)
    if tool:
        print(f"SKIP: {tool} not found")
        return 2
    work = pathlib.Path(tempfile.mkdtemp(prefix="gallery-web-smoke-"))
    suites = []
    aborted = []  # suites that could not run at all (setup failure)

    def run_server_suite(name, fn, **server_args):
        with contextlib.ExitStack() as stack:
            server = GalleryServer(args.gallery, work, **server_args)
            stack.callback(server.stop)
            b = Browser(work, ca_pem=server.ca)
            stack.callback(b.close)
            s = Suite(name, b, server.origin)
            fn(s, server)
            suites.append(s)
        panics = [ln for ln in server.out if "panicked" in ln]
        errs = [ln for ln in server.out if "ERROR" in ln]
        if errs:
            print("server errors:\n  " + "\n  ".join(errs[-20:]))
        if panics:
            s.results.append(("server did not panic", False, panics[0], 0))

    def guarded(name, fn, *a, **kw):
        try:
            fn(*a, **kw)
        except Exception:
            aborted.append(name)
            print(f"  ABORTED {name}:\n{traceback.format_exc()}", flush=True)

    def run_mock():
        with contextlib.ExitStack() as stack:
            srv = devserver.make_server(0)
            threading.Thread(target=srv.serve_forever, daemon=True).start()
            stack.callback(srv.server_close)
            stack.callback(srv.shutdown)
            b = Browser(work)
            stack.callback(b.close)
            s = Suite("mock", b, f"http://localhost:{srv.server_address[1]}")
            mock_suite(s)
            suites.append(s)

    try:
        if args.suite in ("mock", "all"):
            print("mock suite (tests/web/devserver.py)", flush=True)
            guarded("mock", run_mock)
        if args.suite in ("stub", "real", "all") and not pathlib.Path(args.gallery).exists():
            print(f"SKIP server suites: {args.gallery} missing (cargo build -p gallery-server)")
        else:
            if args.suite in ("stub", "all"):
                print("stub suite (gallery serve, dev.insecure_stub_auth)", flush=True)
                guarded("stub", run_server_suite, "stub", lambda s, _server: stub_suite(s), stub=True)
            if args.suite in ("real", "all"):
                runs = [("real", real_suite, 10)]
                if not args.no_slow:
                    runs.append(("reauth", reauth_suite, 1))
                for name, fn, minutes in runs:
                    print(f"{name} suite (gallery serve, real authentication, auth.reauth_minutes = {minutes})", flush=True)
                    guarded(name, run_server_suite, name, fn, stub=False, reauth_minutes=minutes)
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
