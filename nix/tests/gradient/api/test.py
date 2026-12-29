# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

# Exercises the Gradient REST API surface on a single node - every management
# endpoint is hit directly (curl) and, where the CLI exposes it, also through
# `gradient`. Resources are created at runtime so the creation endpoints are
# tested too. No worker / build store is present, so build-dependent endpoints
# are checked for correct empty/not-found behaviour. Endpoints needing external
# services (OIDC, SMTP e-mail verification, Git host webhooks, proto websockets,
# build-request dispatch) have dedicated tests and are out of scope here.

import base64
import compression.zstd
import hashlib
import json
import time
from urllib.parse import quote

API = "http://gradient.local/api/v1"
CLI = "gradient"

start_all()
machine.wait_for_unit("gradient-server.service")
machine.wait_for_open_port(3000)
machine.wait_for_unit("nginx.service")


def banner(msg):
    print(f"\n=== {msg} ===")


def regular_file_contents_to_nar_and_zstd(contents):
    def encode_nar_string_field(field):
        return len(field).to_bytes(8, "little") + field + b"\0" * (-len(field) % 8)

    nar = b"".join(encode_nar_string_field(field) for field in (
        b"nix-archive-1", b"(", b"type", b"regular", b"contents", contents, b")"))
    return nar, compression.zstd.compress(nar)


def curl(method, path, token=None, body=None, headers=None):
    cmd = f"curl -sS -X {method} {API}/{path}"
    if token:
        cmd += f" -H 'Authorization: Bearer {token}'"
    if body is not None:
        cmd += f" -H 'Content-Type: application/json' -d '{body}'"
    for h in headers or []:
        cmd += f" -H '{h}'"
    text, _, http_status = machine.succeed(cmd + " -w '\\n%{http_code}'").rpartition("\n")
    return text, int(http_status)


def api(method, path, token=None, body=None):
    text, http_status = curl(method, path, token=token, body=body)
    j = json.loads(text)
    assert (http_status, j["error"]) == (200, False), f"{method} {path}: {http_status} {text}"
    return j["message"]


def expect_api_refusal(http_status, method, path, token=None, body=None, missing=None):
    text, answered = curl(method, path, token=token, body=body)
    j = json.loads(text)
    assert (answered, j["error"]) == (http_status, True), \
        f"{method} {path}: expected a refusal with {http_status}, got {answered} {text}"
    assert j["message"] != "Not Found", f"{method} {path}: no such route"
    if missing:
        assert j["missing_permissions"] == [missing], f"{method} {path}: {text}"
    return j["message"]


def cli(args):
    return machine.succeed(f"{CLI} --json {args}")


def status(method, path, token=None, code=200):
    cmd = f"curl -sS -o /dev/null -w '%{{http_code}}' -X {method} {API}/{path}"
    if token:
        cmd += f" -H 'Authorization: Bearer {token}'"
    out = machine.succeed(cmd).strip()
    assert out == str(code), f"{method} {path}: expected {code}, got {out}"


def accept_invite(kind, scope, invitee_token):
    """Redeem the pending invitation for `scope` as the invitee.

    The token travels in the invitation mail; `GET /user/requests` is the
    in-app equivalent, and either way redemption needs the invitee's session.
    """
    invites = api("GET", "user/requests", token=invitee_token)["invites"]
    invite = next(
        (i for i in invites if i["kind"] == kind and i["scope"] == scope), None
    )
    assert invite, f"no pending {kind} invitation for {scope}: {invites}"
    api("POST", "user/invites/accept", token=invitee_token,
        body=json.dumps({"token": invite["token"]}))


# ── Phase 0: health ───────────────────────────────────────────────────────────
banner("Phase 0: health")
print(machine.succeed(f"curl -sS --fail {API}/health -i"))
api("GET", "health")

# ── Phase 1: auth + registration ──────────────────────────────────────────────
banner("Phase 1: auth")
api("POST", "auth/check-username", body=json.dumps({"username": "operator"}))  # available

api("POST", "auth/basic/register", body=json.dumps({
    "username": "operator", "name": "Operator User",
    "email": "operator@gradient.local", "password": "SecureTest123!",
}))
expect_api_refusal(409, "POST", "auth/basic/register", body=json.dumps({
    "username": "operator", "name": "Operator User",
    "email": "operator@gradient.local", "password": "SecureTest123!",
}))
expect_api_refusal(200, "POST", "auth/check-username",
    body=json.dumps({"username": "operator"}))  # now taken

expect_api_refusal(403, "GET", "projects")  # no token -> rejected

token = api("POST", "auth/basic/login", body=json.dumps({
    "loginname": "operator", "password": "SecureTest123!",
}))
assert token, "login returned empty token"
api("GET", "projects", token=token)  # token authorizes

# A second user, used later for project/cache membership flows. Lookup is by username.
# The auth surface is rate-limited (burst 5, one token refilled every 6s); the
# calls above exhaust the burst, so wait for a token before this 6th request.
member = "teammate"
time.sleep(8)
api("POST", "auth/basic/register", body=json.dumps({
    "username": member, "name": "Team Mate",
    "email": "teammate@gradient.local", "password": "SecureTest123!",
}))
# Membership is invite-based and only the invitee can redeem their own
# invitation, so the second user needs a token from here on, not just in the
# multi-actor phase. One more rate-limit token, hence the wait.
time.sleep(8)
team_token = api("POST", "auth/basic/login", body=json.dumps({
    "loginname": member, "password": "SecureTest123!"}))
assert team_token, "second-user login returned empty token"

# Public/unauthenticated-ish reads.
print(machine.succeed(f"curl -sS {API}/config -i"))
status("GET", "metrics", code=404)  # no metrics token configured

# ── Phase 2: user + api keys ──────────────────────────────────────────────────
banner("Phase 2: user + api keys")
me = api("GET", "user", token=token)
assert me.get("username") == "operator", me

api("PATCH", "user/settings", token=token, body=json.dumps({"name": "Admin Renamed"}))
assert api("GET", "user", token=token).get("name") == "Admin Renamed"

api("GET", "user/keys/permissions", token=token)
api("GET", "user/sessions", token=token)
api("GET", "user/audit-log", token=token)
api("GET", "user/search?q=operator", token=token)

key_token = api("POST", "user/keys", token=token, body=json.dumps({
    "name": "ci-key", "permissions": ["viewProject"]}))
assert key_token.startswith("GRAD"), key_token
expect_api_refusal(409, "POST", "user/keys", token=token,
    body=json.dumps({"name": "ci-key", "permissions": ["viewProject"]}))  # duplicate name
expect_api_refusal(400, "POST", "user/keys", token=token,
    body=json.dumps({"name": "no-perms", "permissions": []}))  # empty permission mask
keys = api("GET", "user/keys", token=token)
key_id = next(k["id"] for k in keys if k["name"] == "ci-key")
# The created key authorizes API calls just like a session token.
api("GET", "projects", token=key_token)
api("POST", f"user/keys/{key_id}/revoke", token=token)
expect_api_refusal(401, "GET", "projects", token=key_token)
api("DELETE", "user/keys", token=token, body=json.dumps({"name": "ci-key"}))

# ── Phase 3: projects (direct + CLI) ─────────────────────────────────────
banner("Phase 3: projects")
project_id = api("PUT", "projects", token=token, body=json.dumps({
    "name": "myproject", "display_name": "My Project", "description": "desc"}))["id"]
expect_api_refusal(409, "PUT", "projects", token=token, body=json.dumps({
    "name": "myproject", "display_name": "Dup", "description": "d"}))  # duplicate name
assert api("GET", "projects/myproject", token=token)["id"] == project_id
projects = api("GET", "projects", token=token)["items"]
assert any(o["id"] == project_id for o in projects)
assert api("GET", "project-name-available?name=unused", token=token) is True
api("GET", "public-projects", token=token)
api("PATCH", "projects/myproject", token=token, body=json.dumps({"display_name": "My Project 2"}))
assert api("GET", "projects/myproject", token=token)["display_name"] == "My Project 2"

ssh_key = api("GET", "projects/myproject/ssh", token=token)
assert ssh_key.startswith("ssh-ed25519 "), ssh_key
assert api("POST", "projects/myproject/ssh", token=token) != ssh_key, "ssh key should rotate"

api("GET", "projects/myproject/users", token=token)
api("GET", "projects/myproject/subscribe", token=token)

role_id = api("POST", "projects/myproject/roles", token=token, body=json.dumps({
    "name": "viewers", "permissions": ["viewProject"]}))["id"]
expect_api_refusal(409, "POST", "projects/myproject/roles", token=token,
    body=json.dumps({"name": "viewers", "permissions": ["viewProject"]}))  # duplicate name
api("GET", "projects/myproject/roles", token=token)
api("GET", f"projects/myproject/roles/{role_id}", token=token)
api("PATCH", f"projects/myproject/roles/{role_id}", token=token, body=json.dumps({"name": "viewers2"}))
api("DELETE", f"projects/myproject/roles/{role_id}", token=token)

# Project membership is invite-based: POST records an invitation, and the
# membership exists only once the invitee redeems it. Members are referenced by
# username; "View"/"Write" are built-in roles.
api("POST", "projects/myproject/users", token=token,
    body=json.dumps({"user": member, "role": "View"}))
expect_api_refusal(409, "POST", "projects/myproject/users", token=token,
    body=json.dumps({"user": member, "role": "View"}))  # already invited
assert not any(m["id"] == member for m in api("GET", "projects/myproject/users", token=token)), \
    "an invitation must not create the membership"
assert any(i["user"] == member for i in api("GET", "projects/myproject/invitations", token=token)), \
    "invitation not listed"

# Revoking withdraws the offer; re-inviting and accepting is what adds them.
api("DELETE", "projects/myproject/invitations", token=token, body=json.dumps({"user": member}))
assert not any(i["user"] == member for i in api("GET", "projects/myproject/invitations", token=token)), \
    "invitation not revoked"
api("POST", "projects/myproject/users", token=token,
    body=json.dumps({"user": member, "role": "View"}))
accept_invite("project", "myproject", team_token)
assert any(m["id"] == member for m in api("GET", "projects/myproject/users", token=token)), "member not added"
assert not any(i["user"] == member for i in api("GET", "projects/myproject/invitations", token=token)), \
    "an accepted invitation must not stay pending"
api("PATCH", "projects/myproject/users", token=token,
    body=json.dumps({"user": member, "role": "Write"}))
api("DELETE", "projects/myproject/users", token=token, body=json.dumps({"user": member}))
assert not any(m["id"] == member for m in api("GET", "projects/myproject/users", token=token)), "member not removed"

# CLI: configure, then create/list/show/delete a second project.
machine.succeed(f"{CLI} config Server http://gradient.local")
machine.succeed(f"{CLI} config AuthToken {token}")
cli("project create --name cliproject --display-name 'CLI Project' --description d")
api("GET", "projects/cliproject", token=token)  # CLI-created project visible via API
cli("project list")
cli("project select cliproject")
cli("project show")
cli("project delete --yes")
expect_api_refusal(404, "GET", "projects/cliproject", token=token)  # gone
machine.succeed(f"{CLI} project select myproject")

# ── Phase 4: tasks (direct + CLI) ──────────────────────────────────────────
banner("Phase 4: tasks")
proj_id = api("PUT", "tasks/myproject", token=token, body=json.dumps({
    "name": "mytask", "display_name": "My Task", "description": "d",
    "repository": "git@github.com:Wavelens/Gradient.git", "wildcard": "packages.*"}))["id"]
expect_api_refusal(409, "PUT", "tasks/myproject", token=token, body=json.dumps({
    "name": "mytask", "display_name": "Dup", "description": "d",
    "repository": "git@github.com:Wavelens/Gradient.git", "wildcard": "packages.*"}))  # duplicate name
expect_api_refusal(400, "PUT", "tasks/myproject", token=token, body=json.dumps({
    "name": "build-request", "display_name": "Reserved", "description": "d",
    "repository": "git@github.com:Wavelens/Gradient.git", "wildcard": "packages.*"}))  # reserved name
assert api("GET", "tasks/myproject/mytask", token=token)["id"] == proj_id
assert any(p["id"] == proj_id for p in api("GET", "tasks/myproject", token=token)["items"])

# A new task must not start above GRADIENT_EVAL_MAX_KEEP (5 here). It used
# to be created at the hardcoded 30, so the very first save - the frontend sends
# the whole form back - was rejected by the server's own value (#561).
fresh = api("GET", "tasks/myproject/mytask", token=token)
assert fresh["keep_evaluations"] == 5, fresh
api("PATCH", "tasks/myproject/mytask", token=token,
    body=json.dumps({"keep_evaluations": fresh["keep_evaluations"]}))
expect_api_refusal(400, "PATCH", "tasks/myproject/mytask", token=token,
    body=json.dumps({"keep_evaluations": 6}))  # above the server maximum
expect_api_refusal(400, "PATCH", "tasks/myproject/mytask", token=token,
    body=json.dumps({"keep_evaluations": 0}))  # below the floor
assert api("GET", "projects/myproject/task-name-available?name=unused", token=token) is True
api("GET", "tasks/myproject/mytask/details", token=token)
api("PATCH", "tasks/myproject/mytask", token=token, body=json.dumps({"display_name": "MP2"}))
page = api("GET", "tasks/myproject/mytask/entry-points", token=token)
assert page == {"entry_points": [], "total": 0, "failed_attributes": [], "skipped_attributes": []}, f"fresh task should page no entry points: {page}"
api("GET", "tasks/myproject/mytask/metrics", token=token)
assert api("GET", "tasks/myproject/mytask/evaluations", token=token) == [], \
    "fresh task should have no evaluations"

api("POST", "tasks/myproject/mytask/triggers", token=token, body=json.dumps({
    "config": {"type": "polling", "interval_secs": 3600}}))
api("GET", "tasks/myproject/mytask/triggers", token=token)

api("GET", "tasks/myproject/mytask/actions", token=token)
api("POST", "tasks/myproject/mytask/active", token=token)   # enable
api("DELETE", "tasks/myproject/mytask/active", token=token)  # disable
expect_api_refusal(400, "POST", "tasks/myproject/mytask/check-repository", token=token)  # no internet in the test
assert api("GET", "tasks/myproject/mytask/flake-inputs", token=token) == []
badge, http_status = curl("GET", "tasks/myproject/mytask/badge", token=token)
assert http_status == 200 and "unknown" in badge, f"{http_status} {badge}"

# CLI: create/list/show/delete a second task under the selected project.
machine.succeed(f"{CLI} task select mytask")
cli("task create --name clitask --display-name 'CLI Task' --description d "
    "--repository git@github.com:Wavelens/Gradient.git --wildcard 'packages.*'")
api("GET", "tasks/myproject/clitask", token=token)
cli("task list")
machine.succeed(f"{CLI} task select clitask")
cli("task show")
cli("task delete --yes")
expect_api_refusal(404, "GET", "tasks/myproject/clitask", token=token)
machine.succeed(f"{CLI} task select mytask")

# Task transfer: move a throwaway task to a second project owned by the caller.
api("PUT", "projects", token=token, body=json.dumps({
    "name": "destproject", "display_name": "Dest", "description": "d"}))
api("PUT", "tasks/myproject", token=token, body=json.dumps({
    "name": "transferme", "display_name": "Transfer", "description": "d",
    "repository": "git@github.com:Wavelens/Gradient.git", "wildcard": "packages.*"}))
api("POST", "tasks/myproject/transferme/transfer", token=token,
    body=json.dumps({"project": "destproject"}))
api("GET", "tasks/destproject/transferme", token=token)               # now under destproject
expect_api_refusal(404, "GET", "tasks/myproject/transferme", token=token)  # gone from myproject

# ── Phase 5: workers (direct + CLI) ───────────────────────────────────────────
banner("Phase 5: workers")
reg = api("POST", "projects/myproject/workers", token=token, body=json.dumps({
    "display_name": "api-worker"}))
assert reg.get("token") and len(reg["token"]) == 64, reg
api_worker = reg["id"]
assert any(w["worker_id"] == api_worker
           for w in api("GET", "projects/myproject/workers", token=token))
api("PATCH", f"projects/myproject/workers/{api_worker}", token=token,
    body=json.dumps({"display_name": "api-worker-2"}))
api("DELETE", f"projects/myproject/workers/{api_worker}", token=token)

cli_worker = json.loads(cli("worker register --display-name cli-worker"))["message"]["id"]
assert any(w["worker_id"] == cli_worker
           for w in api("GET", "projects/myproject/workers", token=token))
cli("worker list")
cli(f"worker delete {cli_worker} --yes")
assert not any(w["worker_id"] == cli_worker
               for w in api("GET", "projects/myproject/workers", token=token))

# ── Phase 6: caches (direct + CLI) ────────────────────────────────────────────
banner("Phase 6: caches")
api("PUT", "caches", token=token, body=json.dumps({
    "name": "maincache", "display_name": "Main", "description": "d", "priority": 10}))
expect_api_refusal(409, "PUT", "caches", token=token, body=json.dumps({
    "name": "maincache", "display_name": "Dup", "description": "d", "priority": 10}))  # duplicate name
api("GET", "caches/maincache", token=token)
assert any(c["name"] == "maincache" for c in api("GET", "caches", token=token)["items"])
assert api("GET", "cache-name-available?name=unused", token=token) is True
api("GET", "public-caches", token=token)
api("GET", "caches/maincache/public-key", token=token)
api("GET", "caches/maincache/key", token=token)
api("GET", "caches/maincache/stats", token=token)
api("GET", "caches/maincache/members", token=token)
api("GET", "caches/maincache/roles", token=token)
api("GET", "caches/maincache/upstream-caches", token=token)
api("PATCH", "caches/maincache", token=token, body=json.dumps({"priority": 20}))
# Subscribe the project so the cache is usable in project context.
api("POST", "projects/myproject/subscribe/maincache", token=token)
expect_api_refusal(409, "POST", "projects/myproject/subscribe/maincache", token=token)  # already subscribed

cli("cache create --name clicache --display-name 'CLI Cache' --description d --priority 5")
api("GET", "caches/clicache", token=token)
cli("cache list")
cli("cache show clicache")
cli("cache delete clicache --yes")
expect_api_refusal(404, "GET", "caches/clicache", token=token)

# ── Phase 6b: cache sub-resources (members, roles, upstream caches, subscription) ───
banner("Phase 6b: cache members / roles / upstream caches")
# Members are invited, not added (second user, by username; "View"/"Write" are
# built-in cache roles).
api("POST", "caches/maincache/members", token=token,
    body=json.dumps({"user": member, "role": "View"}))
expect_api_refusal(409, "POST", "caches/maincache/members", token=token,
    body=json.dumps({"user": member, "role": "View"}))  # already invited
assert not any(m["id"] == member for m in api("GET", "caches/maincache/members", token=token)), \
    "a cache invitation must not create the membership"
assert any(i["user"] == member for i in api("GET", "caches/maincache/invitations", token=token)), \
    "cache invitation not listed"
accept_invite("cache", "maincache", team_token)
assert any(m["id"] == member for m in api("GET", "caches/maincache/members", token=token)), \
    "cache member not added"
api("PATCH", "caches/maincache/members", token=token,
    body=json.dumps({"user": member, "role": "Write"}))
api("DELETE", "caches/maincache/members", token=token, body=json.dumps({"user": member}))
assert not any(m["id"] == member for m in api("GET", "caches/maincache/members", token=token)), \
    "cache member not removed"

# Custom cache role lifecycle.
crole_id = api("POST", "caches/maincache/roles", token=token, body=json.dumps({
    "name": "cacheviewers", "permissions": ["viewCache"]}))["id"]
expect_api_refusal(409, "POST", "caches/maincache/roles", token=token,
    body=json.dumps({"name": "cacheviewers", "permissions": ["viewCache"]}))  # duplicate name
api("GET", f"caches/maincache/roles/{crole_id}", token=token)
api("PATCH", f"caches/maincache/roles/{crole_id}", token=token,
    body=json.dumps({"name": "cacheviewers2"}))
api("DELETE", f"caches/maincache/roles/{crole_id}", token=token)

# HTTP upstream lifecycle (self-contained: no second cache needed).
up_id = api("PUT", "caches/maincache/upstream-caches", token=token, body=json.dumps({
    "type": "http", "display_name": "mirror",
    "url": "https://cache.example.com",
    "public_key": "cache.example.com-1:" + "A" * 44}))
assert any(u["id"] == up_id for u in api("GET", "caches/maincache/upstream-caches", token=token)), \
    "upstream not created"
api("PATCH", f"caches/maincache/upstream-caches/{up_id}", token=token, body=json.dumps({
    "url": "https://mirror.example.com",
    "public_key": "mirror.example.com-1:" + "B" * 44}))
api("DELETE", f"caches/maincache/upstream-caches/{up_id}", token=token)

# Project subscription removal then restore.
api("DELETE", "projects/myproject/subscribe/maincache", token=token)
api("POST", "projects/myproject/subscribe/maincache", token=token)

# ── Phase 7: cache NAR upload surface (direct + CLI) ──────────────────────────
# No Nix store needed. The server can decode the zstd file. It can check NarHash,
# NarSize and references against the decoded NAR. The test driver can build the
# actual NAR for one regular file and compress it with zstd.
banner("Phase 7: cache NAR upload / list / show / stats / delete")
assert api("GET", "caches/maincache/nars", token=token)["items"] == [], "cache starts empty"

cli_hash = "00000000000000000000000000000000"
uploaded_uncompressed_nar_bytes, uploaded_zstd_compressed_nar_bytes = (
    regular_file_contents_to_nar_and_zstd(b"gradient-test-nar-payload"))
nar_hash = "sha256:" + hashlib.sha256(uploaded_uncompressed_nar_bytes).hexdigest()
nar_size_byte_length = len(uploaded_uncompressed_nar_bytes)
file_hash = "sha256:" + hashlib.sha256(uploaded_zstd_compressed_nar_bytes).hexdigest()
compressed_nar_file_byte_length = len(uploaded_zstd_compressed_nar_bytes)
machine.succeed(
    f"echo {base64.b64encode(uploaded_zstd_compressed_nar_bytes).decode()} | base64 -d > /tmp/cli.nar")
machine.succeed(
    "cat > /tmp/cli.narinfo <<'EOF'\n"
    f"StorePath: /nix/store/{cli_hash}-test\n"
    f"URL: nar/{cli_hash}.nar.zst\n"
    "Compression: zstd\n"
    f"FileHash: {file_hash}\n"
    f"FileSize: {compressed_nar_file_byte_length}\n"
    f"NarHash: {nar_hash}\n"
    f"NarSize: {nar_size_byte_length}\n"
    "References: \n"
    "EOF"
)
cli("cache upload --nar-file /tmp/cli.nar --narinfo /tmp/cli.narinfo maincache")

nars = api("GET", "caches/maincache/nars", token=token)["items"]
assert any(n["hash"] == cli_hash for n in nars), f"uploaded NAR missing: {nars}"
api("GET", f"caches/maincache/nars/{cli_hash}", token=token)
api("GET", "caches/maincache/nars/stats", token=token)
api("GET", f"caches/maincache/nars/available?hash={cli_hash}", token=token)
cli("cache nar list maincache")
cli(f"cache nar show maincache {cli_hash}")
cli("cache nar stats maincache")

# Second NAR via direct multipart upload.
direct_hash = "11111111111111111111111111111111"
machine.succeed("cp /tmp/cli.nar /tmp/direct.nar")
narinfo_json = json.dumps({
    "store_path": f"/nix/store/{direct_hash}-test",
    "file_hash": file_hash, "file_size": compressed_nar_file_byte_length,
    "nar_hash": nar_hash, "nar_size": nar_size_byte_length,
    "references": [], "deriver": None,
})
machine.succeed(f"cat > /tmp/direct.narinfo.json <<'EOF'\n{narinfo_json}\nEOF")
machine.succeed(
    f"curl -sS --fail -X POST {API}/caches/maincache/nars "
    f"-H 'Authorization: Bearer {token}' "
    "-F 'narinfo=</tmp/direct.narinfo.json;type=application/json' "
    "-F 'nar=@/tmp/direct.nar'"
)
nars = api("GET", "caches/maincache/nars", token=token)["items"]
assert any(n["hash"] == direct_hash for n in nars), f"direct-uploaded NAR missing: {nars}"

# Delete one via CLI, one via direct API.
cli(f"cache nar delete maincache {cli_hash} -y")
status("DELETE", f"caches/maincache/nars/{direct_hash}", token=token, code=204)
remaining = api("GET", "caches/maincache/nars", token=token)["items"]
assert not any(n["hash"] in (cli_hash, direct_hash) for n in remaining), remaining

# ── Phase 7b: cache active / public toggles ───────────────────────────────────
banner("Phase 7b: cache active / public toggles")
api("POST", "caches/maincache/public", token=token)
api("DELETE", "caches/maincache/public", token=token)
api("POST", "caches/maincache/active", token=token)
api("DELETE", "caches/maincache/active", token=token)

# ── Phase 8: build-dependent endpoints (no builds present) ────────────────────
banner("Phase 8: build-dependent endpoints respond on empty state")
missing = "00000000-0000-0000-0000-0000000000ff"
expect_api_refusal(404, "GET", f"evals/{missing}", token=token)
expect_api_refusal(404, "GET", f"evals/{missing}/builds", token=token)
expect_api_refusal(404, "GET", f"builds/{missing}", token=token)
expect_api_refusal(404, "GET", f"builds/{missing}/graph", token=token)
expect_api_refusal(404, "GET", f"commits/{missing}", token=token)

# ── Phase 8b: permissions (multi-actor) ───────────────────────────────────────
# The second user acts with their own token (obtained in phase 1). The built-in
# "View" role grants read access but none of the project-management permissions,
# so those mutations must be rejected; promotion to "Admin" then unlocks them.
banner("Phase 8b: permissions (multi-actor)")

# Non-member cannot read a private project.
expect_api_refusal(404, "GET", "projects/myproject", token=team_token)

# Operator invites "View". A pending invitation grants nothing on its own - the
# access arrives with the acceptance - after which the member can read but not
# manage.
api("POST", "projects/myproject/users", token=token, body=json.dumps({"user": member, "role": "View"}))
expect_api_refusal(404, "GET", "projects/myproject", token=team_token)   # still nothing
accept_invite("project", "myproject", team_token)
api("GET", "projects/myproject", token=team_token)                                    # ViewProject granted
expect_api_refusal(403, "PATCH", "projects/myproject", token=team_token, missing="manageProjectSettings",
    body=json.dumps({"display_name": "hijack"}))                              # no ManageProjectSettings
expect_api_refusal(403, "PUT", "tasks/myproject", token=team_token, missing="createTask", body=json.dumps({
    "name": "sneak", "display_name": "x", "description": "d",
    "repository": "git@github.com:Wavelens/Gradient.git", "wildcard": "packages.*"}))  # no CreateTask
expect_api_refusal(403, "POST", "projects/myproject/users", token=team_token, missing="manageMembers",
    body=json.dumps({"user": "operator", "role": "View"}))                    # no ManageMembers
expect_api_refusal(403, "DELETE", "projects/myproject", token=team_token, missing="deleteProject")

# Promote to "Admin": the same mutation now succeeds.
api("PATCH", "projects/myproject/users", token=token, body=json.dumps({"user": member, "role": "Admin"}))
api("PATCH", "projects/myproject", token=team_token, body=json.dumps({"display_name": "Admin Edit OK"}))

# The operator can change the project settings, a viewProject key of the same user can't.
view_key = api("POST", "user/keys", token=token, body=json.dumps({"name": "view-key", "permissions": ["viewProject"]}))
api("GET", "projects/myproject", token=view_key)
expect_api_refusal(403, "PATCH", "projects/myproject", token=view_key, missing="manageProjectSettings",
    body=json.dumps({"display_name": "hijack"}))
api("PATCH", "projects/myproject", token=token, body=json.dumps({"display_name": "Operator Edit OK"}))

# Remove the member; read access is revoked again.
api("DELETE", "projects/myproject/users", token=token, body=json.dumps({"user": member}))
expect_api_refusal(404, "GET", "projects/myproject", token=team_token)

# ── Phase 8c: admin state export (superuser) ──────────────────────────────────
# The export endpoint mirrors the live system back into a declarative
# `services.gradient.state` shape so operators can codify it in nix.
banner("Phase 8c: admin state export")

# Non-superuser callers are rejected.
status("GET", "admin/state", token=token, code=403)

# Elevate `operator` to superuser directly (postgres is trust-auth here). The
# quoted heredoc keeps the reserved `"user"` table name intact.
machine.succeed("""
cat > /tmp/superuser.sql <<'EOF'
UPDATE "user" SET superuser = true WHERE username = 'operator';
EOF
""")
machine.succeed("su postgres -c 'psql -d gradient -f /tmp/superuser.sql'")

# JSON format returns the full StateConfiguration shape with secrets redacted.
state = api("GET", "admin/state?format=json", token=token)
assert "operator" not in state["users"], state["users"]
assert {"stateadmin", "statemember"} <= state["users"].keys(), state["users"]
assert state["projects"]["myproject"]["created_by"] == "", state["projects"]["myproject"]
assert "myproject" in state["projects"], state["projects"]
assert "mytask" in state["tasks"], state["tasks"]
assert "maincache" in state["caches"], state["caches"]
assert state["projects"]["myproject"]["private_key_file"] == "REPLACE_WITH_CREDENTIAL_FILE"
assert state["caches"]["maincache"]["signing_key_file"] == "REPLACE_WITH_CREDENTIAL_FILE"

# Default (nix) format renders a pasteable expression carrying the same resources.
nix_out = machine.succeed(f"curl -sS -H 'Authorization: Bearer {token}' {API}/admin/state")
assert nix_out.startswith("# `GET /admin/state` generated this file."), nix_out
for needle in ["myproject = {", "mytask = {", "maincache = {", 'signing_key_file = "REPLACE_WITH_CREDENTIAL_FILE";']:
    assert needle in nix_out, f"missing {needle!r} in nix export:\n{nix_out}"

# ── Phase 8d: declarative state apply (#347) ──────────────────────────────────
# The server provisions `services.gradient.state` at startup. Verify every
# resource type landed and that permissions / the API key are enforced.
banner("Phase 8d: declarative state apply")

# #349: secrets mlock within the systemd default LimitMEMLOCK.
assert "mlock failed" not in machine.succeed("journalctl -u gradient-server --no-pager"), \
    "mlock warnings present under the default LimitMEMLOCK"

# State user + password applied; superuser flag unlocks the admin export.
time.sleep(8)
sa_token = api("POST", "auth/basic/login", body=json.dumps({
    "loginname": "stateadmin", "password": "admin_password"}))
assert sa_token, "state admin login returned empty token"
status("GET", "admin/state", token=sa_token, code=200)  # superuser applied

project = api("GET", "projects/stateproject", token=sa_token)
assert project["display_name"] == "State Project" and project["description"] == "Provisioned by state", project

# Membership + custom role applied (statemember holds the state-managed role).
# The project-users list returns the role name in the `name` field.
members = {m["id"]: m["name"] for m in api("GET", "projects/stateproject/users", token=sa_token)}
assert members.get("stateadmin") == "Admin", members
assert members.get("statemember") == "releaser", members
releaser = next(r for r in api("GET", "projects/stateproject/roles", token=sa_token)["roles"]
                if r["name"] == "releaser")
assert set(releaser["permissions"]) == {"viewProject", "triggerEvaluation"}, releaser

proj = api("GET", "tasks/stateproject/statetask", token=sa_token)
assert proj["concurrency"] == "hard_abort", proj
assert proj["keep_evaluations"] == 5, proj
state_sub = next(s for s in api("GET", "projects/stateproject/subscribe", token=sa_token)
                 if s["name"] == "statecache")
assert state_sub["managed"] is True and state_sub["sign_outputs"] is False, state_sub
assert proj["wildcard"] == "packages.x86_64-linux.**", proj
state_triggers = {t["type"]: t for t in api("GET", "tasks/stateproject/statetask/triggers", token=sa_token)}
assert {"polling", "time", "reporter_pull_request"} <= state_triggers.keys(), state_triggers
pr_config = state_triggers["reporter_pull_request"]["config"]
assert pr_config["branches"] == ["main", "flake-update/*"], pr_config
assert pr_config["require_approval"] is False, pr_config
assert pr_config["actions"] == ["opened", "synchronize", "reopened"], pr_config

# Cache applied with members, custom role and upstream.
cache = api("GET", "caches/statecache", token=sa_token)
assert cache["public"] is True and cache["priority"] == 20 and cache["max_storage_gb"] == 5, cache
assert cache["pull_through"] is False, cache
assert any(m["id"] == "statemember" for m in api("GET", "caches/statecache/members", token=sa_token))
assert any(r["name"] == "cachereaders"
           for r in api("GET", "caches/statecache/roles", token=sa_token)["roles"])
assert any(u["url"] == "https://cache.nixos.org"
           for u in api("GET", "caches/statecache/upstream-caches", token=sa_token))

# Worker registration applied with its capability gates.
worker = next(w for w in api("GET", "projects/stateproject/workers", token=sa_token)
              if w["worker_id"] == "a0000000-0000-0000-0000-0000000000aa")
assert worker["enable_eval"] is True and worker["enable_network"] is True, worker
assert worker["enable_secrets"] is False and worker["enable_exec"] is False, worker

# team workers
team_worker_id = "a0000000-0000-0000-0000-0000000000bb"
sa_workers = api("GET", "projects/stateproject/workers", token=sa_token)
team_worker = next(w for w in sa_workers if w["worker_id"] == team_worker_id)
assert team_worker["team"] == "stateteam", team_worker

for method, change in [("PATCH", json.dumps({"active": False})), ("DELETE", None)]:
    refused = expect_api_refusal(
        409, method, f"projects/stateproject/workers/{team_worker_id}", token=sa_token, body=change)
    assert refused == "team workers are managed on the team page", refused

team_workers = api("GET", "teams/stateteam/workers", token=sa_token)
assert [w["worker_id"] for w in team_workers] == [team_worker_id], team_workers

test_res = api("POST", f"projects/stateproject/workers/{team_worker_id}/test", token=sa_token)
assert test_res["connected"] is False and test_res["ok"] is False, test_res

banner("Teams")
member_token = api("POST", "auth/basic/login", body=json.dumps({
    "loginname": "statemember", "password": "admin_password"}))

state_team_members = {m["user"]: m["role"] for m in api("GET", "teams/stateteam/members", token=sa_token)}
assert state_team_members == {"stateadmin": "admin", "statemember": "member"}, state_team_members
assert any(g["team"] == "stateteam" and g["users"] and g["workers"]
           for g in api("GET", "projects/stateproject/teams", token=sa_token))

api("PUT", "teams", token=sa_token, body=json.dumps({"name": "runtimeteam", "display_name": "Runtime Team"}))
assert any(t["name"] == "runtimeteam" and t["role"] == "admin" for t in api("GET", "teams", token=sa_token))

api("PUT", "projects", token=sa_token, body=json.dumps({
    "name": "teamproject", "display_name": "Team Project", "description": ""}))
status("GET", "projects/teamproject", token=member_token, code=404)

assert api("POST", "projects/teamproject/teams", token=sa_token, body=json.dumps({
    "team": "runtimeteam", "role": "View", "users": True, "workers": False,
})) == "Team granted"
assert api("POST", "teams/runtimeteam/members", token=sa_token,
           body=json.dumps({"user": "statemember", "role": "member",
                            "add_as_member_immediately": True})) == "User added"

# The project is private: only the team grant lets statemember read it.
api("GET", "projects/teamproject", token=member_token)
patch_code = machine.succeed(
    f"curl -sS -o /dev/null -w '%{{http_code}}' -X PATCH {API}/projects/teamproject"
    f" -H 'Authorization: Bearer {member_token}' -H 'Content-Type: application/json'"
    """ -d '{"display_name": "nope"}'""").strip()
assert patch_code == "403", patch_code

api("DELETE", "teams/runtimeteam/members", token=sa_token, body=json.dumps({"user": "statemember"}))
status("GET", "projects/teamproject", token=member_token, code=404)

expect_api_refusal(409, "DELETE", "teams/runtimeteam/members", token=sa_token, body=json.dumps({"user": "stateadmin"}))

api("PUT", "projects", token=member_token, body=json.dumps({
    "name": "memberproject", "display_name": "Member Project", "description": ""}))
assert api("POST", "projects/memberproject/teams", token=member_token, body=json.dumps({
    "team": "runtimeteam", "role": "View", "users": True, "workers": False,
})) == "Request sent"
request = next(r for r in api("GET", "teams/runtimeteam/requests", token=sa_token) if r["target"] == "memberproject")
api("POST", f"teams/runtimeteam/requests/{request['id']}", token=sa_token, body="{}")
assert any(g["team"] == "runtimeteam" and not g["pending"]
           for g in api("GET", "projects/memberproject/teams", token=member_token))

api("DELETE", "teams/runtimeteam", token=sa_token)
assert not any(g["team"] == "runtimeteam" for g in api("GET", "projects/teamproject/teams", token=sa_token))

project_connections = {c["name"]: c for c in api("GET", "projects/stateproject/git-host-connections", token=sa_token)}
assert project_connections["state-events"]["receives_events"], project_connections
assert project_connections["state-events"]["owner"] == {"type": "project", "name": "stateproject"}, project_connections
assert project_connections["state-events"]["managed"] is True, project_connections
assert project_connections["state-events"]["task_count"] == 1, project_connections
fitted_connections = {c["name"]: c for c in api(
    "GET", "projects/stateproject/git-host-connections?repository=" + quote("git@github.com:Wavelens/Gradient.git", safe=""), token=sa_token)}
assert fitted_connections["state-events"]["repository_fit"] == {
    "fits": False, "can_be_selected": False, "linked_account_can_grant": False, "missing_allowed_host": None,
    "reason": "Repository host github.com is neither the connection host gitea.example.com nor one of the connection's allowed repository hosts"}, fitted_connections
state_repository = api("GET", "tasks/stateproject/statetask/repository", token=sa_token)
assert state_repository["git_host_connection"]["name"] == "state-events", state_repository
assert state_repository["chain"]["connection"]["state"], state_repository
assert state_repository["can_edit"] is False, state_repository
assert state_repository["can_create_connection"] is False, state_repository
team_connections = {c["name"]: c for c in api("GET", "teams/stateteam/git-host-connections", token=sa_token)}
assert team_connections["state-status"]["reports_status"], team_connections
assert not team_connections["state-status"]["receives_events"], team_connections

# API key applied: the bearer `GRAD<raw>` authorizes, and its `viewProject`-only
# mask is enforced (a settings mutation is rejected).
state_key = "GRADstatecitokenrawvalue"
api("GET", "projects/stateproject", token=state_key)  # viewProject granted -> authorizes
expect_api_refusal(403, "PATCH", "projects/stateproject", token=state_key, missing="manageProjectSettings",
    body=json.dumps({"display_name": "hijack"}))  # mask lacks ManageProjectSettings

# ── Phase 8e: ssh-ng ─────────────────────────────────────────────────────────
banner("Phase 8e: ssh-ng")
machine.wait_for_open_port(2222)
pub = machine.succeed(
    "mkdir -p /root/.ssh && ssh-keygen -q -t ed25519 -N '' -f /root/.ssh/gradient && cat /root/.ssh/gradient.pub"
).strip()
api("POST", "user/ssh-keys", token=token, body=json.dumps({"name": "vm", "public_key": pub}))
expect_api_refusal(409, "POST", "user/ssh-keys", token=token,
    body=json.dumps({"name": "again", "public_key": pub}))  # one key, one user
ssh = "ssh -p 2222 -i /root/.ssh/gradient -o StrictHostKeyChecking=no -o BatchMode=yes"
machine.succeed(
    "NIX_SSHOPTS='-p 2222 -i /root/.ssh/gradient -o StrictHostKeyChecking=no' "
    "nix --extra-experimental-features nix-command store info --store ssh-ng://myproject@localhost"
)
refused = machine.fail(f"{ssh} myproject@localhost nix-store --serve --write 2>&1")
assert "ssh-ng://" in refused, refused
refused = machine.fail(f"{ssh} unknownproject@localhost nix-daemon --stdio 2>&1 < /dev/null")
assert "Permission denied (publickey)" in refused, refused
assert api("GET", "user/ssh-keys", token=token)[0]["last_used_at"] is not None

# state project can't read back its ssh-ng upload. Round trip via myproject signed cache.
sa_pub = machine.succeed(
    "ssh-keygen -q -t ed25519 -N '' -f /root/.ssh/gradient-sa && cat /root/.ssh/gradient-sa.pub"
).strip()
api("POST", "user/ssh-keys", token=sa_token, body=json.dumps({"name": "vm", "public_key": sa_pub}))
sa_ssh = "NIX_SSHOPTS='-p 2222 -i /root/.ssh/gradient-sa -o StrictHostKeyChecking=no'"
nix = "nix --extra-experimental-features nix-command"
copied = machine.succeed("echo ssh-copy > /tmp/ssh-copy && nix-store --add /tmp/ssh-copy").strip()
machine.succeed(f"{sa_ssh} {nix} copy --to ssh-ng://stateproject@localhost {copied}")
refused = machine.fail(f"{sa_ssh} {nix} path-info --store ssh-ng://stateproject@localhost {copied} 2>&1")
assert "is not valid" in refused, refused
api("POST", "caches/maincache/active", token=token)
user_ssh = sa_ssh.replace("gradient-sa", "gradient")
store = "ssh-ng://myproject@localhost"
machine.succeed(f"{user_ssh} {nix} copy --to {store} {copied}")
machine.succeed(f"{user_ssh} {nix} path-info --store {store} {copied}")
machine.succeed(f"nix-store --delete {copied}")
machine.succeed(f"{user_ssh} {nix} copy --no-check-sigs --from {store} {copied}")
machine.succeed(f"grep -q ssh-copy {copied}")

# ── Phase 9: logout ───────────────────────────────────────────────────────────
banner("Phase 9: logout")
api("POST", "auth/logout", token=token)
expect_api_refusal(401, "GET", "projects", token=token)

# ── Phase 10: a forged X-Forwarded-For header shares the client's rate limit ──
banner("Phase 10: a forged X-Forwarded-For header shares the client's rate limit")
forged_codes = [
    machine.succeed(
        f"curl -sS -o /dev/null -w '%{{http_code}}' -X POST {API}/auth/check-username"
        f" -H 'X-Forwarded-For: 203.0.113.{n}' -H 'Content-Type: application/json'"
        " -d '{\"username\": \"forged\"}'"
    ).strip()
    for n in range(1, 21)
]
assert "429" in forged_codes, forged_codes

banner("API test PASSED")
