"""Starts the server on a free port and calls it: python -m unittest"""

import json
import threading
import unittest
import urllib.error
import urllib.request

import server


class HttpServerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.httpd = server.serve(0)
        cls.base = f"http://127.0.0.1:{cls.httpd.server_address[1]}"
        threading.Thread(target=cls.httpd.serve_forever, daemon=True).start()

    @classmethod
    def tearDownClass(cls):
        cls.httpd.shutdown()

    def get(self, path):
        try:
            with urllib.request.urlopen(self.base + path) as resp:
                return resp.status, json.loads(resp.read())
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read())

    def test_hello(self):
        self.assertEqual(self.get("/hello?name=Ada"), (200, {"message": "Hello, Ada!"}))

    def test_hello_without_a_name(self):
        self.assertEqual(self.get("/hello"), (200, {"message": "Hello, world!"}))

    def test_healthz(self):
        self.assertEqual(self.get("/healthz")[0], 200)

    def test_unknown_path(self):
        self.assertEqual(self.get("/nope")[0], 404)


if __name__ == "__main__":
    unittest.main()
