# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import json
import shlex

API = "http://server/api/v1"
REPOSITORY = "/var/lib/git/acme/widgets"


def banner(msg):
    print(f"\n=== {msg} ===")


def sql(query):
    return server.succeed(
        "runuser -u postgres -- psql -v ON_ERROR_STOP=1 -d gradient -At -c " + shlex.quote(query)
    ).strip()


def poll(query, want, what, timeout=180, details=None):
    seen = None
    for _ in range(timeout // 2):
        seen = sql(query)
        if seen == want:
            return
        server.sleep(2)
    shown = f"\n{sql(details)}" if details else ""
    raise Exception(f"{what}: wanted {want!r}, last saw {seen!r}{shown}")


def journals(since="-600s", lines=60):
    nodes = [(node, "gradient-server") for node in INSTANCES.values()] + fleet_units()
    return "".join(
        f"\n--- {node.name} {unit}:\n"
        + node.execute(f"journalctl -u {unit} --no-pager --since='{since}' | tail -n {lines}")[1]
        for node, unit in nodes
        if node.booted
    )


def get_open_dispatch_server_hostname(job_key):
    return sql(
        "SELECT si.host_name FROM dispatched_job dj "
        "JOIN worker_connection wc ON wc.id = dj.worker_connection "
        "JOIN server_instance si ON si.id = wc.server_instance "
        f"WHERE dj.job_id = '{job_key}' AND dj.finished_at IS NULL;"
    )


def received_status_by_context(sha):
    raw = server.succeed("cat /var/lib/fake-gitea-api/statuses.jsonl 2>/dev/null || true")
    states = {}
    for line in raw.splitlines():
        record = json.loads(line)
        if record["sha"] == sha:
            states[record["context"]] = record["state"]
    return states


def api_get(token, path):
    return json.loads(
        server.succeed(f'curl -sf -H "Authorization: Bearer {token}" {API}/{path}')
    )["message"]


banner("Postgres, S3, the fake Gitea API and the repository come up on the server")
server.start()
server.wait_for_unit("postgresql.target")
server.wait_for_unit("garage.service")
server.wait_for_open_port(3900)
node_id = server.succeed("garage node id 2>/dev/null").strip().splitlines()[0].split("@")[0]
server.succeed(f"garage layout assign -z dc1 -c 1G {node_id}")
server.succeed("garage layout apply --version 1")
server.succeed(f"garage key import --yes -n gradient {S3_ACCESS_KEY_ID} {S3_SECRET_ACCESS_KEY}")
server.succeed("garage bucket create gradient")
server.succeed("garage bucket allow --read --write --owner gradient --key gradient")

server.succeed(
    f"mkdir -p /var/lib/git/acme && {GIT} init -b main {REPOSITORY} "
    f"&& cp /srv/flake.nix {REPOSITORY}/ && {GIT} -C {REPOSITORY} add flake.nix "
    f"&& {GIT} -C {REPOSITORY} -c user.name=t -c user.email=t@t commit -m init"
)
commit = server.succeed(f"{GIT} -C {REPOSITORY} rev-parse HEAD").strip()
server.succeed("chown -R git:git /var/lib/git/acme")
server.wait_for_unit("git-daemon.service")
server.wait_for_unit("fake-gitea-api.service")
server.wait_for_open_port(3001)
server.wait_for_unit("nginx.service")

banner("Both instances register with a liveness lock and share one SSH host key")
start_all()
for node in INSTANCES.values():
    node.wait_for_unit("gradient-server.service")
    node.wait_for_open_port(3000)
    node.wait_for_open_port(2222)
poll(
    "SELECT string_agg(host_name, ',' ORDER BY host_name) FROM server_instance WHERE ended_at IS NULL;",
    "instance1,instance2",
    "the two instances did not both register",
)
host_keys = {
    name: server.succeed(f"ssh-keyscan -p 2222 -t ed25519 {name} 2>/dev/null | grep ssh-ed25519").split()[-1]
    for name in INSTANCES
}
assert len(set(host_keys.values())) == 1, f"the instances present different SSH host keys: {host_keys}"

login = json.dumps({"loginname": "admin", "password": "admin_password"})
token = json.loads(
    server.succeed(
        f"curl -sf -X POST -H 'Content-Type: application/json' -d {shlex.quote(login)} {API}/auth/basic/login"
    )
)["message"]
for _ in range(4):
    api_get(token, "projects")

wait_workers_ready()

banner("The slow build starts on a worker")
build_query = (
    "SELECT db.id FROM derivation_build db JOIN derivation d ON d.id = db.derivation "
    "WHERE d.name = 'gate-blocker'"
)
poll(f"SELECT count(*) FROM ({build_query}) b;", "1", "the evaluation did not create the build", timeout=600)
build = sql(build_query + ";")
job_key = f"build:{build}"
evaluation = sql(f"SELECT evaluation FROM build_job WHERE derivation_build = '{build}' LIMIT 1;")

builder = None
for _ in range(150):
    builder = next((node for node in WORKER_NODES if node.execute("pgrep -f 'sandbox[P]ipeDir'")[0] == 0), None)
    if builder:
        break
    server.sleep(2)
assert builder, f"no worker started the build:{journals()}"
dispatch = sql(f"SELECT id FROM dispatched_job WHERE job_id = '{job_key}' AND finished_at IS NULL;")
dead = get_open_dispatch_server_hostname(job_key)
assert dead in INSTANCES, f"no instance holds the open dispatch row of {job_key}: {dead!r}"
survivor = next(name for name in INSTANCES if name != dead)
dead_id = sql(f"SELECT id FROM server_instance WHERE host_name = '{dead}' AND ended_at IS NULL;")
print(f"{builder.name} builds {job_key} for {dead}; {survivor} survives")

banner(f"SIGKILL the gradient server on {dead}")
INSTANCES[dead].succeed("systemctl kill -s KILL gradient-server.service && systemctl stop gradient-server.service")

poll(
    f"SELECT (ended_at IS NOT NULL)::text FROM server_instance WHERE id = '{dead_id}';",
    "true",
    f"{survivor} did not end the dead instance",
    timeout=120,
)
poll(
    "SELECT si.host_name FROM dispatched_job dj "
    "JOIN worker_connection wc ON wc.id = dj.worker_connection "
    "JOIN server_instance si ON si.id = wc.server_instance "
    f"WHERE dj.id = '{dispatch}' AND dj.finished_at IS NULL AND wc.disconnected_at IS NULL;",
    survivor,
    "the worker did not reattach its running build to the surviving instance",
)

banner(f"{dead} restarts on its old base directory while the build is still active")
INSTANCES[dead].succeed("systemctl start gradient-server.service")
INSTANCES[dead].wait_for_open_port(3000)
poll(
    f"SELECT count(*) FROM server_instance WHERE host_name = '{dead}' AND ended_at IS NULL;",
    "1",
    f"the restarted server on {dead} did not register",
)
restarted_id = sql(f"SELECT id FROM server_instance WHERE host_name = '{dead}' AND ended_at IS NULL;")

banner("The build finishes and the evaluation completes")
builder.succeed("timeout 30 sh -c 'echo released > /run/sandboxPipeDir/gate'")
status = None
for _ in range(150):
    status = api_get(token, f"evals/{evaluation}")["status"]
    if status in ("Completed", "Failed", "Aborted"):
        break
    server.sleep(2)
assert status == "Completed", f"the evaluation is {status}:{journals()}"

banner("Each instance returns the same build log")
build_job = sql(f"SELECT id FROM build_job WHERE derivation_build = '{build}' LIMIT 1;")
logs = {}
for _ in range(30):
    logs = {
        name: server.succeed(
            f"curl -sf -H 'Accept: text/plain' -H 'Authorization: Bearer {token}' "
            f"http://{name}:3000/api/v1/builds/{build_job}/log"
        )
        for name in INSTANCES
    }
    if all("before the gate" in log and "after the gate" in log for log in logs.values()):
        break
    server.sleep(2)
assert len(set(logs.values())) == 1, f"the instances return different build logs: {logs}"
assert "before the gate" in logs[survivor] and "after the gate" in logs[survivor], (
    f"the build log misses lines: {logs[survivor]!r}"
)

attempts = sql(
    "SELECT count(*)::text || ' ' || string_agg(outcome::text, ',') "
    f"FROM build_attempt WHERE derivation_build = '{build}';"
)
assert attempts == "1 1", f"the build did not finish in its first attempt: {attempts}"
dispatches = sql(
    "SELECT count(*) FILTER (WHERE finished_at IS NOT NULL AND outcome = 0)::text || ' ' || count(*)::text "
    f"FROM dispatched_job WHERE job_id = '{job_key}';"
)
assert dispatches == "1 1", f"the build has other dispatch rows than one completed one: {dispatches}"
poll("SELECT count(*) FROM dispatched_job WHERE finished_at IS NULL;", "0", "dispatch rows stay open", timeout=60)
open_connections = sql(
    f"SELECT count(*) FROM worker_connection WHERE server_instance = '{dead_id}' AND disconnected_at IS NULL;"
)
assert open_connections == "0", f"{open_connections} connections of the dead instance stay open"

banner("The fake Gitea API received success and the outbox settled")
states = {}
for _ in range(60):
    states = received_status_by_context(commit)
    if states and all(state == "success" for state in states.values()):
        break
    server.sleep(2)
assert states and all(state == "success" for state in states.values()), (
    f"the last commit statuses of {commit} are {states}"
)
# Kind 7 compacts the evaluation cache 15 minutes after an evaluation on purpose.
unsettled = "FROM pending_delivery WHERE delivered_at IS NULL AND failed_at IS NULL AND kind <> 7"
poll(
    f"SELECT count(*) {unsettled};",
    "0",
    "deliveries stay unsettled",
    timeout=120,
    details=f"SELECT kind, key, attempts, next_attempt_at, claimed_by, last_error {unsettled};",
)
failed = sql("SELECT count(*) FROM pending_delivery WHERE failed_at IS NOT NULL;")
assert failed == "0", f"{failed} deliveries failed"

banner("A crashed VM releases the liveness lock through TCP keepalive")
INSTANCES[dead].crash()
poll(
    f"SELECT (ended_at IS NOT NULL)::text FROM server_instance WHERE id = '{restarted_id}';",
    "true",
    f"{survivor} did not end the instance of the crashed VM",
    timeout=180,
)
for _ in range(4):
    assert api_get(token, f"evals/{evaluation}")["status"] == "Completed"

banner("multi-instance test PASSED")
