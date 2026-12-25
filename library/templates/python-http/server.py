"""__APP_NAME__: a small HTTP API, standard library only.

GET /hello?name=Ada answers {"message": "Hello, Ada!"}; GET /healthz answers
200. Add routes in ROUTES.
"""

import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit


def hello(query):
    who = (query.get("name") or [""])[0].strip() or "world"
    return 200, {"message": f"Hello, {who}!"}


def healthz(_query):
    return 200, {"status": "ok"}


ROUTES = {"/hello": hello, "/healthz": healthz}


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        url = urlsplit(self.path)
        route = ROUTES.get(url.path)
        status, body = route(parse_qs(url.query)) if route else (404, {"error": "not found"})
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, fmt, *args):
        print(f"{self.address_string()} {fmt % args}", flush=True)


def serve(port):
    return ThreadingHTTPServer(("0.0.0.0", port), Handler)


if __name__ == "__main__":
    port = int(os.environ.get("PORT", "8080"))
    print(f"__APP_NAME__ listening on :{port}", flush=True)
    serve(port).serve_forever()
