# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import http.client
import http.server
import json
import os
import pathlib
import subprocess
import sys
import threading
import time

LOAD_BALANCER = "192.0.2.1"
INNER_LOAD_BALANCER = "10.1.0.9"
CLIENT = "203.0.113.7"


class GradientServer(http.server.BaseHTTPRequestHandler):
    def answer(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        body = json.dumps(dict(self.headers.items())).encode()
        self.send_response(200)
        self.send_header("X-Answered-By", "gradient-server")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_POST = answer

    def log_message(self, *_):
        pass


def request(path, source="127.0.0.1", forwarded_for=None, body=None):
    connection = http.client.HTTPConnection(
        source, 8080, timeout=20, source_address=(source, 0)
    )
    headers = {"Host": "gradient.example.org"}
    if forwarded_for:
        headers["X-Forwarded-For"] = forwarded_for
    connection.request("POST" if body else "GET", path, body=body, headers=headers)
    response = connection.getresponse()
    return response.status, response.getheader("X-Answered-By"), response.read()


def proxied_request_headers(path, source="127.0.0.1", forwarded_for=None):
    status, answered_by, body = request(path, source, forwarded_for)
    assert (status, answered_by) == (200, "gradient-server"), (path, status, body)
    return json.loads(body)


def client_addresses(source, forwarded_for):
    headers = proxied_request_headers("/api/v1/health", source, forwarded_for)
    return [address.strip() for address in headers["X-Forwarded-For"].split(",")]


def start(proxy, config):
    if proxy == "caddy":
        return subprocess.Popen(
            ["caddy", "run", "--adapter", "caddyfile", "--config", config]
        )
    folder = pathlib.Path(os.environ["TMPDIR"], "nginx")
    folder.mkdir(exist_ok=True)
    own_config = folder / "nginx.conf"
    own_config.write_text(
        pathlib.Path(config)
        .read_text()
        .replace("/run/nginx", str(folder))
        .replace("/var/cache/nginx", str(folder))
    )
    return subprocess.Popen(
        ["nginx", "-e", "stderr", "-p", str(folder), "-c", str(own_config)]
        + ["-g", "master_process off; user root root;"]
    )


def wait_until_open(process):
    for _ in range(100):
        assert process.poll() is None, "the proxy stopped during start"
        try:
            request("/")
            return
        except ConnectionRefusedError:
            time.sleep(0.1)
    raise AssertionError("the proxy did not open port 8080")


def check_forwarded_headers(proxy):
    expected = {
        "Host": "gradient.example.org",
        "X-Forwarded-For": "127.0.0.1",
        "X-Forwarded-Host": "gradient.example.org",
        "X-Forwarded-Proto": "http",
    }
    if proxy == "nginx":
        expected["X-Real-IP"] = "127.0.0.1"
    for path in (
        "/api/v1/health",
        "/cache/main/nix-cache-info",
        "/cache/main/proto",
        "/channel/main/nixexprs.tar.xz",
        "/scim/v2/Users",
        "/proto",
    ):
        headers = {
            name.lower(): value for name, value in proxied_request_headers(path).items()
        }
        seen = {name: headers.get(name.lower()) for name in expected}
        assert seen == expected, (path, seen)


def check_frontend():
    status, answered_by, body = request("/projects")
    assert (status, answered_by, body) == (200, None, b"frontend page"), body


def check_body_limit():
    for path in ("/api/v1/x", "/cache/x", "/scim/v2/Users"):
        assert request(path, body=b"x" * 1024)[0] == 200, path
        status, _, _ = request(path, body=b"x" * 4096)
        assert status == 413, (path, status)


def check(proxy, default_config, load_balancer_config):
    process = start(proxy, default_config)
    try:
        wait_until_open(process)
        check_forwarded_headers(proxy)
        check_frontend()
        check_body_limit()
        assert client_addresses("127.0.0.1", CLIENT) == ["127.0.0.1"]
        assert client_addresses(LOAD_BALANCER, CLIENT) == [LOAD_BALANCER]
    finally:
        process.terminate()
        process.wait()

    process = start(proxy, load_balancer_config)
    try:
        wait_until_open(process)
        assert client_addresses("127.0.0.1", CLIENT) == ["127.0.0.1"]
        chain = f"198.51.100.1, {CLIENT}, {INNER_LOAD_BALANCER}"
        trusted = (LOAD_BALANCER, INNER_LOAD_BALANCER)
        seen = client_addresses(LOAD_BALANCER, chain)
        assert [a for a in seen if a not in trusted][-1] == CLIENT, seen
    finally:
        process.terminate()
        process.wait()


for command in (
    ["ip", "link", "set", "lo", "up"],
    ["ip", "address", "add", f"{LOAD_BALANCER}/32", "dev", "lo"],
):
    subprocess.run(command, check=True)

server = http.server.ThreadingHTTPServer(("127.0.0.1", 3000), GradientServer)
threading.Thread(target=server.serve_forever, daemon=True).start()

arguments = sys.argv[1:]
for offset in range(0, len(arguments), 3):
    check(*arguments[offset : offset + 3])
    print(f"{arguments[offset]}: all checks passed")
