#!/usr/bin/env python3
"""Browser-side helper for the emulator end-to-end procedure (scripts/emulator-e2e.sh).

Talks to a *test* gallery server the way the web UI does (session cookie, CSRF header)
so the procedure needs no browser: first-run setup with password + TOTP, login (fresh
re-authentication), pairing codes, the device list and device revocation.

State (session cookie, TOTP secret, password) lives in <state-dir>/admin.json; the
state directory is a throwaway temp dir. Never point this at a real server.

Usage:
  e2e-server.py --origin https://gallery.test:8443 --connect 127.0.0.1:8443 \
                --ca ca.pem --state DIR <command> [args]
Commands:
  setup <setup-token>   create the admin "admin" (password + TOTP) and log in
  login                 password + TOTP login (refreshes the re-auth window)
  pair                  print a pairing string (gallery-pair:v1?server=…&code=…)
  devices               print the account's devices as JSON
  revoke <device-id>    revoke a device
  get <path>            GET /api/v1<path> with the session, print the JSON
"""
import argparse
import base64
import hashlib
import hmac
import http.client
import json
import os
import secrets
import socket
import ssl
import struct
import sys
import time
from pathlib import Path
from urllib.parse import urlsplit


def totp(secret_b32: str, at: float, step: int = 30, digits: int = 6) -> str:
    key = base64.b32decode(secret_b32.upper() + "=" * (-len(secret_b32) % 8))
    counter = struct.pack(">Q", int(at // step))
    mac = hmac.new(key, counter, hashlib.sha1).digest()
    off = mac[-1] & 0x0F
    code = (struct.unpack(">I", mac[off:off + 4])[0] & 0x7FFFFFFF) % (10 ** digits)
    return str(code).zfill(digits)


class _Conn(http.client.HTTPSConnection):
    """TLS against the public host name (SNI + certificate check), TCP to a local address."""

    def __init__(self, host, port, target, ctx):
        super().__init__(host, port, context=ctx, timeout=30)
        self._target = target

    def connect(self):
        sock = socket.create_connection(self._target, self.timeout)
        self.sock = self._context.wrap_socket(sock, server_hostname=self.host)


class Client:
    def __init__(self, origin: str, connect: str, ca: str, state_dir: Path):
        self.origin = origin.rstrip("/")
        u = urlsplit(self.origin)
        self.host = u.hostname
        self.port = u.port or 443
        chost, _, cport = connect.rpartition(":")
        self.connect_host, self.connect_port = chost, int(cport)
        self.ctx = ssl.create_default_context(cafile=ca)
        self.state_file = state_dir / "admin.json"
        self.state = json.loads(self.state_file.read_text()) if self.state_file.exists() else {}

    def save(self):
        # Holds the admin password, TOTP secret and cookie: created 0600 from the start
        # (never readable through the umask), then renamed over the old state.
        tmp = self.state_file.with_name(self.state_file.name + ".tmp")
        try:
            tmp.unlink()
        except FileNotFoundError:
            pass
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write(json.dumps(self.state, indent=1))
        os.replace(tmp, self.state_file)

    def request(self, method: str, path: str, body=None):
        conn = _Conn(self.host, self.port, (self.connect_host, self.connect_port), self.ctx)
        headers = {"Origin": self.origin, "X-Requested-With": "gallery",
                   "Accept": "application/json"}
        data = None
        if body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        if self.state.get("cookie"):
            headers["Cookie"] = self.state["cookie"]
        conn.request(method, "/api/v1" + path, body=data, headers=headers)
        resp = conn.getresponse()
        raw = resp.read()
        for k, v in resp.getheaders():
            if k.lower() == "set-cookie" and v.startswith("__Host-gallery="):
                cookie = v.split(";", 1)[0]
                if cookie.split("=", 1)[1]:
                    self.state["cookie"] = cookie
                    self.save()
        conn.close()
        payload = json.loads(raw) if raw else None
        if resp.status >= 400:
            raise SystemExit(f"{method} {path}: HTTP {resp.status} {payload}")
        return payload

    def fresh_code(self) -> str:
        # The server refuses a TOTP step twice; wait for a step not used yet.
        last = self.state.get("last_totp_step", -1)
        while int(time.time() // 30) <= last:
            time.sleep(1)
        now = time.time()
        self.state["last_totp_step"] = int(now // 30)
        self.save()
        return totp(self.state["totp_secret"], now)

    def setup(self, token: str):
        password = secrets.token_urlsafe(18)
        begin = self.request("POST", "/auth/setup/begin", {
            "setup_token": token, "username": "admin", "display_name": "E2E admin",
            "method": "password"})
        self.state.update(username="admin", password=password,
                          totp_secret=begin["totp"]["secret"])
        self.save()
        # emulator-e2e.sh takes an existing admin.json for a finished setup: a setup
        # that fails or is interrupted must not leave one behind.
        done = False
        try:
            res = self.request("POST", "/auth/setup", {
                "setup_token": token, "ceremony_id": begin["ceremony_id"],
                "proof": {"method": "password", "password": password,
                          "totp_code": self.fresh_code()}})
            done = True
        finally:
            if not done:
                self.state_file.unlink(missing_ok=True)
        print(json.dumps(res))

    def login(self):
        res = self.request("POST", "/auth/password/login", {
            "username": self.state["username"], "password": self.state["password"]})
        res = self.request("POST", "/auth/totp/verify", {
            "login_ticket": res["login_ticket"], "code": self.fresh_code(), "method": "totp"})
        if res.get("status") != "logged_in":
            raise SystemExit(f"login: {res}")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--origin", required=True)
    p.add_argument("--connect", required=True, help="host:port to connect to")
    p.add_argument("--ca", required=True)
    p.add_argument("--state", required=True, type=Path)
    p.add_argument("command")
    p.add_argument("args", nargs="*")
    a = p.parse_args()
    a.state.mkdir(mode=0o700, parents=True, exist_ok=True)
    a.state.chmod(0o700)
    c = Client(a.origin, a.connect, a.ca, a.state)
    if a.command == "setup":
        c.setup(a.args[0])
    elif a.command == "login":
        c.login()
    elif a.command == "pair":
        c.login()
        print(c.request("POST", "/account/devices/pairing", {})["qr_payload"])
    elif a.command == "devices":
        print(json.dumps(c.request("GET", "/account/devices"), indent=1))
    elif a.command == "revoke":
        c.request("DELETE", f"/account/devices/{int(a.args[0])}")
        print("revoked", a.args[0])
    elif a.command == "get":
        print(json.dumps(c.request("GET", a.args[0]), indent=1, ensure_ascii=False))
    else:
        p.error(f"unknown command {a.command}")


if __name__ == "__main__":
    sys.exit(main())
