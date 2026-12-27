# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import shlex

BASE = "http://server"
VIA = {"worker_id": PROXY_ID, "display_name": "Test Proxy"}


def banner(msg):
    print(f"\n=== {msg} ===")


def sql(query):
    return server.succeed(
        "runuser -u postgres -- psql -v ON_ERROR_STOP=1 -d gradient -At -c " + shlex.quote(query)
    ).strip()


def write_proxy_vm_workers_json(workers):
    offered = ["network", "secrets", "eval", "build"]
    capabilities = {name: name in offered for name in [*offered, "core", "federate", "exec", "cache"]}
    vm_kind = {"architectures": [SYSTEM], "system_features": [], "capabilities": capabilities,
               "cores": 2, "ram_mb": 2048, "slots": 2}
    config = json.dumps({"vm_kinds": [vm_kind], "workers": workers})
    proxy.succeed(
        f"mkdir -p $(dirname {PROXY_CONFIG_FILE}) && printf %s {shlex.quote(config)} > {PROXY_CONFIG_FILE}.new "
        f"&& mv {PROXY_CONFIG_FILE}.new {PROXY_CONFIG_FILE}"
    )


def read_proxy_json_messages():
    lines = proxy.succeed("journalctl -u test-proxy.service -o cat --no-pager").splitlines()
    return [json.loads(line) for line in lines if line.startswith("{")]


def wait_for_proxy_message(what, wanted):
    with proxy.nested(f"waiting for {what}"):
        retry(lambda _: any(wanted(message) for message in read_proxy_json_messages()), timeout_seconds=60)
    return next(message for message in read_proxy_json_messages() if wanted(message))


def find_project_worker(worker_id):
    workers = api(server, BASE, "GET", "projects/project/workers", token)
    return next((worker for worker in workers if worker["worker_id"] == worker_id), None)


def wait_for_worker(what, wanted):
    with server.nested(f"waiting until the added worker {what}"):
        retry(lambda _: wanted(find_project_worker(ADDED_WORKER_ID)), timeout_seconds=120)


banner("The proxy signs in without a worker")
start_all()
server.wait_for_unit("git-daemon.service")
server.succeed(
    f"{GIT} init -b main /var/lib/git/widgets && cp /srv/flake.nix /var/lib/git/widgets/ "
    f"&& {GIT} -C /var/lib/git/widgets add flake.nix "
    f"&& {GIT} -C /var/lib/git/widgets -c user.name=t -c user.email=t@t commit -m init "
    "&& chown -R git:git /var/lib/git/widgets"
)
server.wait_for_unit("gradient-server.service")
server.wait_for_open_port(3000)
token = login(server, BASE, "admin_password")

write_proxy_vm_workers_json([])
proxy.succeed("systemctl start test-proxy.service")
sign_in = wait_for_proxy_message("the sign-in", lambda message: "signed_in_at_version" in message)
assert sign_in["signed_in_at_version"] >= 79, sign_in

banner("The server reports the queued evaluation to the proxy")
eval_id = api(server, BASE, "POST", "tasks/project/widgets/evaluate", token)["id"]
report = wait_for_proxy_message(
    "queued work", lambda message: message.get("queued", {}).get("builtin", {}).get("jobs", 0) > 0
)
assert report["queued"]["builtin"]["jobs"] == 1 and report["running"] == {}, report
status = api(server, BASE, "GET", f"evals/{eval_id}", token)["status"]
assert status == "Queued", f"the evaluation does not wait for a VM of the proxy: {status}"

banner("The added worker signs in with its token and starts the build")
write_proxy_vm_workers_json([{"worker_id": ADDED_WORKER_ID, "display_name": "vm-1", "wants_signin": True}])
sign_in_token = wait_for_proxy_message(
    "the sign-in token", lambda message: message.get("accepted") == ADDED_WORKER_ID
)["sign_in_token"]
worker.succeed(f"umask 077 && printf '*:%s' {sign_in_token} > /run/worker_peers")
worker.succeed("systemctl start gradient-worker.service")
wait_for_worker("is connected", lambda entry: entry["connected"])
added_worker = find_project_worker(ADDED_WORKER_ID)
assert added_worker["via"] == VIA and added_worker["display_name"] == "vm-1", added_worker
assert "via" not in find_project_worker(PROXY_ID), "the proxy is listed as an added worker"

for _ in range(90):
    if worker.execute("pgrep -f 'sandbox[P]ipeDir'")[0] == 0:
        break
    worker.sleep(2)
else:
    raise Exception("the worker did not start the build")
wait_for_proxy_message(
    "the running build", lambda message: message.get("running", {}).get(ADDED_WORKER_ID, {}).get("jobs") == 1
)

banner("The drained worker finishes its build")
api(server, BASE, "PATCH", f"projects/project/workers/{ADDED_WORKER_ID}", token, {"draining": True})
wait_for_worker("drains", lambda entry: entry["requested_by_admin"] and entry["live"]["draining"])
worker.succeed("timeout 30 sh -c 'echo released > /run/sandboxPipeDir/gate'")
wait_for_green_evaluation(server, BASE, token, eval_id, timeout=180)
wait_for_worker("is idle", lambda entry: entry["live"]["assigned_job_count"] == 0)
builders = sql(
    "SELECT DISTINCT wc.worker_id || ' ' || coalesce(wc.proxy_worker_id, '-') FROM dispatched_job dj "
    "JOIN worker_connection wc ON wc.id = dj.worker_connection;"
)
assert builders == f"{ADDED_WORKER_ID} {PROXY_ID}", f"other workers took jobs: {builders}"

banner("The worker leaves the list")
write_proxy_vm_workers_json([])
wait_for_worker("is gone", lambda entry: entry is None)
worker.wait_until_succeeds(
    "journalctl -u gradient-worker.service --no-pager | grep -F 'unknown worker id or wrong token'",
    timeout=timedelta(seconds=120),
)
assert find_project_worker(ADDED_WORKER_ID) is None, "the worker came back with its used token"
open_connections = sql("SELECT string_agg(worker_id, ',') FROM worker_connection WHERE disconnected_at IS NULL;")
assert open_connections == PROXY_ID, f"unexpected open connections: {open_connections}"
assert sql("SELECT count(*) FROM drained_worker;") == "0", "the drain of the removed worker is still stored"
proxy_connections = sql(f"SELECT count(*) FROM worker_connection WHERE worker_id = '{PROXY_ID}';")
assert proxy_connections == "1", f"the proxy connected {proxy_connections} times"
