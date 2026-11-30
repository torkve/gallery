#!/usr/bin/env python3
"""Static development server for the web client in mock mode (no backend).

Serves web/ at / the way gallery-server does: explicit content types, the same
Content-Security-Policy, SPA fallback for HTML navigations, docs/api-examples at
/mock/api-examples/. /api/* answers 404 (mock mode never reaches the network).

    python3 tests/web/devserver.py [--port 8000]
    then open http://localhost:8000/?mock=1
"""

import argparse
import hashlib
import http.server
import pathlib
import socketserver

ROOT = pathlib.Path(__file__).resolve().parents[2]
WEB = ROOT / "web"
EXAMPLES = ROOT / "docs" / "api-examples"

# Keep in sync with crates/gallery-server/src/security.rs.
CSP = (
    "default-src 'self'; script-src 'self'; style-src 'self'; "
    "img-src 'self' blob:; media-src 'self' blob:; connect-src 'self'; font-src 'self'; "
    "worker-src 'self'; manifest-src 'self'; object-src 'none'; base-uri 'none'; "
    "form-action 'self'; frame-ancestors 'none'"
)

TYPES = {
    ".html": "text/html; charset=utf-8",
    ".js": "text/javascript; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".json": "application/json",
    ".webmanifest": "application/manifest+json",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".woff2": "font/woff2",
    ".txt": "text/plain; charset=utf-8",
}


def resolve(path: str):
    """Maps a URL path to a file under web/ or docs/api-examples, or None."""
    rel = path.lstrip("/") or "index.html"
    segments = rel.split("/")
    if any(not s or s.startswith(".") for s in segments):
        return None
    if rel.startswith("mock/api-examples/"):
        base, rel = EXAMPLES, rel[len("mock/api-examples/"):]
    else:
        base = WEB
    candidate = (base / rel).resolve()
    if base.resolve() not in candidate.parents or not candidate.is_file():
        return None
    if candidate.suffix not in TYPES or candidate.name == "README.md":
        return None
    return candidate


def etag_matches(values, etag):
    """Whether If-None-Match header values match etag: comma-separated lists, `*`,
    strong or weak (W/) tags compared exactly, as gallery-server's web.rs does."""
    for value in values:
        for tag in value.split(","):
            tag = tag.strip()
            if tag == "*" or tag.removeprefix("W/") == etag:
                return True
    return False


class Handler(http.server.BaseHTTPRequestHandler):
    server_version = "gallery-devserver"

    def log_message(self, fmt, *args):  # quiet unless --verbose
        if self.server.verbose:
            super().log_message(fmt, *args)

    def _send(self, status, body=b"", ctype="application/json", extra=None):
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        if status != 304:
            # A 304's Content-Length would have to be the 200's; omit it as
            # gallery-server does.
            self.send_header("Content-Length", str(len(body)))
        self.send_header("Content-Security-Policy", CSP)
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("Cache-Control", "no-cache")
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def _not_found(self):
        self._send(404, b'{"error":{"code":"not_found","message":"not found"}}')

    def do_HEAD(self):
        self.do_GET()

    def do_GET(self):
        path = self.path.split("?", 1)[0].split("#", 1)[0]
        if path == "/api" or path.startswith("/api/"):
            return self._not_found()
        f = resolve(path)
        if f is None:
            last = path.rsplit("/", 1)[-1]
            if "text/html" in self.headers.get("Accept", "") and "." not in last:
                f = WEB / "index.html"
            else:
                return self._not_found()
        data = f.read_bytes()
        etag = '"%s"' % hashlib.sha256(data).hexdigest()[:32]
        if etag_matches(self.headers.get_all("If-None-Match") or [], etag):
            return self._send(304, b"", TYPES[f.suffix], {"ETag": etag})
        self._send(200, data, TYPES[f.suffix], {"ETag": etag})

    def _method_not_allowed(self):
        self._send(
            405,
            b'{"error":{"code":"method_not_allowed","message":"method not allowed"}}',
            extra={"Allow": "GET, HEAD"},
        )

    def __getattr__(self, name):
        # Any method other than GET/HEAD (POST, OPTIONS, TRACE, made-up ones):
        # 405 with Allow, as gallery-server answers, instead of the stdlib's 501.
        if name.startswith("do_"):
            return self._method_not_allowed
        raise AttributeError(name)


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def make_server(port=0, verbose=False):
    srv = Server(("127.0.0.1", port), Handler)
    srv.verbose = verbose
    return srv


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--port", type=int, default=8000)
    ap.add_argument("--verbose", action="store_true")
    args = ap.parse_args()
    srv = make_server(args.port, args.verbose)
    print(f"serving web/ on http://localhost:{srv.server_address[1]}/?mock=1")
    srv.serve_forever()


if __name__ == "__main__":
    main()
