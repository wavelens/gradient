# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

API_KEY = "stub-api-key"
STATE = {"status": 200, "branch": "main", "answers": {}}
STATS = {"requests": 0}
LOCK = threading.Lock()


class Handler(BaseHTTPRequestHandler):
    def json_response(self, body, code=200):
        raw = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def error(self, code, message):
        self.json_response({"error": True, "message": message}, code=code)

    def do_GET(self):
        url = urlsplit(self.path)
        if url.path == "/control/stats":
            with LOCK:
                return self.json_response(dict(STATS))
        if url.path != "/api/v1/tasks/wavelens/dotfiles/deployable-builds":
            return self.error(404, "not found")
        if self.headers.get("Authorization") != f"Bearer {API_KEY}":
            return self.error(401, "unauthorized")

        query = parse_qs(url.query, strict_parsing=True)
        with LOCK:
            STATS["requests"] += 1
            status, branch, answers = STATE["status"], STATE["branch"], STATE["answers"]
        if status != 200:
            return self.error(status, "scripted error")
        answer = answers.get(query["attribute"][0]) if query["branch"] == [branch] else None
        self.json_response({
            "error": False,
            "message": answer or {"newest": None, "deployable": None, "newer_run_in_progress": False},
        })

    def do_POST(self):
        if self.path != "/control/state":
            return self.error(404, "not found")
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        with LOCK:
            STATE.update({"status": 200, "branch": "main", "answers": {}})
            STATE.update(body)
            STATS["requests"] = 0
        self.json_response({"error": False, "message": "ok"})


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
