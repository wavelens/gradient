# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import json
import re
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

STATUS_PATH = re.compile(r"^/api/v1/repos/([^/]+)/([^/]+)/statuses/([0-9a-f]{40})$")
LOG_FILE = sys.argv[2]


class Handler(BaseHTTPRequestHandler):
    def answer(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(length) or b"{}")
        match = STATUS_PATH.match(self.path)
        if not match:
            self.answer(404, {"message": "not found"})
            return
        owner, repo, sha = match.groups()
        record = {"owner": owner, "repo": repo, "sha": sha, **body}
        with open(LOG_FILE, "a") as log:
            log.write(json.dumps(record) + "\n")
        self.answer(201, {"id": 1, **record})

    def do_GET(self):
        self.answer(404, {"message": "not found"})


ThreadingHTTPServer(("", int(sys.argv[1])), Handler).serve_forever()
