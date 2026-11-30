#!/usr/bin/env python3
"""Unit tests of tests/web/devserver.py (no browser): conditional GET handling.

    python3 tests/web/devserver_test.py
"""

import pathlib
import sys
import threading
import unittest
import urllib.error
import urllib.request

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import devserver  # noqa: E402


class EtagMatching(unittest.TestCase):
    def test_lists_wildcard_weak_and_exact(self):
        m = devserver.etag_matches
        self.assertTrue(m(['"abc"'], '"abc"'))
        self.assertTrue(m(['"x", W/"abc"'], '"abc"'))
        self.assertTrue(m(['"x"', '"abc"'], '"abc"'))
        self.assertTrue(m(["*"], '"abc"'))
        self.assertFalse(m([], '"abc"'))
        # A tag that merely contains the ETag is a different tag.
        self.assertFalse(m(['"zz"abc""'], '"abc"'))
        self.assertFalse(m(['"abcd"'], '"abc"'))


class ConditionalGet(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.srv = devserver.make_server(0)
        threading.Thread(target=cls.srv.serve_forever, daemon=True).start()
        cls.url = "http://127.0.0.1:%d/index.html" % cls.srv.server_address[1]
        with urllib.request.urlopen(cls.url) as r:
            cls.etag = r.headers["ETag"]

    @classmethod
    def tearDownClass(cls):
        cls.srv.shutdown()
        cls.srv.server_close()

    def response(self, inm):
        req = urllib.request.Request(self.url, headers={"If-None-Match": inm})
        try:
            with urllib.request.urlopen(req) as r:
                return r.status, r.headers
        except urllib.error.HTTPError as e:
            return e.code, e.headers

    def status(self, inm):
        return self.response(inm)[0]

    def test_not_modified_has_no_content_length(self):
        status, headers = self.response(self.etag)
        self.assertEqual(status, 304)
        self.assertEqual(headers["ETag"], self.etag)
        self.assertIsNone(headers["Content-Length"])

    def test_other_methods_are_405_with_allow(self):
        for method in ("POST", "PUT", "DELETE", "OPTIONS", "TRACE", "BREW"):
            req = urllib.request.Request(self.url, method=method, data=b"" if method == "POST" else None)
            with self.assertRaises(urllib.error.HTTPError) as cm:
                urllib.request.urlopen(req)
            self.assertEqual(cm.exception.code, 405, method)
            self.assertEqual(cm.exception.headers["Allow"], "GET, HEAD", method)

    def test_text_assets_are_served(self):
        base = self.url.rsplit("/", 1)[0]
        with urllib.request.urlopen(base + "/js/media/README.txt") as r:
            self.assertEqual(r.status, 200)
            self.assertEqual(r.headers["Content-Type"], "text/plain; charset=utf-8")

    def test_status(self):
        self.assertEqual(self.status(self.etag), 304)
        self.assertEqual(self.status("*"), 304)
        self.assertEqual(self.status('"other", W/' + self.etag), 304)
        self.assertEqual(self.status('"x' + self.etag.strip('"') + 'y"'), 200)


if __name__ == "__main__":
    unittest.main()
