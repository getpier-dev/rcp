"""For scripts/test-windows.ps1: a release folder and the parts of Pier that RCP calls.

    python fake-pier.py PORT SITE_DIR LOG
"""
import http.server
import json
import sys

port, site, log = int(sys.argv[1]), sys.argv[2], sys.argv[3]


class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a):
        super().__init__(*a, directory=site)

    def reply(self, body, kind="application/json"):
        body = body.encode()
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/api/v1/me":
            self.reply(json.dumps({"name": "ci", "scopes": ["context:read", "context:write"]}))
        elif self.path.startswith("/api/v1/context/"):
            self.reply("# Context\nfrom-pier-é", "text/markdown; charset=utf-8")
        else:
            super().do_GET()

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"])).decode()
        with open(log, "a", encoding="utf-8") as f:
            f.write(self.path + " " + body + "\n")
        self.reply(json.dumps({"status": "saved", "receipt": "r1"}))

    def log_message(self, *a):
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
