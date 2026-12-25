"""Starts the server on a free port and talks MCP to it: python -m unittest"""

import json
import threading
import unittest
import urllib.error
import urllib.request

import server


class McpServerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.httpd = server.serve(0)
        cls.base = f"http://127.0.0.1:{cls.httpd.server_address[1]}"
        threading.Thread(target=cls.httpd.serve_forever, daemon=True).start()

    @classmethod
    def tearDownClass(cls):
        cls.httpd.shutdown()

    def rpc(self, method, params=None, msg_id=1):
        body = {"jsonrpc": "2.0", "method": method, "params": params or {}}
        if msg_id is not None:
            body["id"] = msg_id
        req = urllib.request.Request(
            self.base + "/mcp",
            data=json.dumps(body).encode(),
            headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream"},
        )
        with urllib.request.urlopen(req) as resp:
            raw = resp.read()
            return resp.status, (json.loads(raw) if raw else None)

    def test_initialize(self):
        status, reply = self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}})
        self.assertEqual(status, 200)
        self.assertEqual(reply["result"]["protocolVersion"], "2025-06-18")
        self.assertIn("tools", reply["result"]["capabilities"])

    def test_notification_is_accepted(self):
        status, reply = self.rpc("notifications/initialized", msg_id=None)
        self.assertEqual(status, 202)
        self.assertIsNone(reply)

    def test_lists_and_calls_hello(self):
        _, listed = self.rpc("tools/list")
        self.assertEqual([t["name"] for t in listed["result"]["tools"]], ["hello"])
        _, called = self.rpc("tools/call", {"name": "hello", "arguments": {"name": "Ada"}})
        self.assertEqual(called["result"]["content"][0]["text"], "Hello, Ada!")
        self.assertFalse(called["result"]["isError"])

    def test_unknown_method(self):
        _, reply = self.rpc("nope")
        self.assertEqual(reply["error"]["code"], -32601)

    def test_healthz(self):
        with urllib.request.urlopen(self.base + "/healthz") as resp:
            self.assertEqual(resp.status, 200)


if __name__ == "__main__":
    unittest.main()
