# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

# Exec jobs in cloud-hypervisor guests on two workers: `stopper` stops its guests with the
# worker, `keeper` keeps them. Covers guest units, pre-warm and pause, the PreWarmVms clamp
# and the surplus stop, the guest store image with the program substituted into it and no
# host store, the virtiofs work share, tap networking with NAT and the
# guest DNS forwarder, the agent protocol, exit codes, retries, maxSilent, abort, both restart
# modes with log replay and JobLost from a restarted agent and the SSH gateway after a
# resume: attach to the program terminal, a new shell, the task login, a forward to a
# declared port and a refused forward, secrets from the project store, a repository sops file
# and the worker sops files with masked output and a secret name in two sources, a phase, an
# uploaded output with a range download, the tree patch, the job token behind `gradient build`
# and its revocation, addresses a guest cannot connect to, a two-node job across both workers on routed guest subnets, a custom
# image booted cold on the worker that allows custom images with the program started in the
# flake directory, a custom image without the guest agent, a guest booted cold with its own
# CPUs, memory and `/work` disk size and a guest size no worker can hold. Not covered: the
# browser terminal and the serial console (no browser in the test), VFIO, USB/IP, /dev relays,
# the nested kvm device. The CI host must offer nested KVM (kvm_intel or kvm_amd with
# nested=1), since the workers boot guests in a VM.

import ipaddress
import json
import re
import time
import tomllib

API = "http://gradient.local/api/v1"
GUESTS = "/var/lib/gradient-worker/guests"
GUEST_UNIT = re.compile(r"gradient-guest@[0-9a-f]{16}\.service")
WORKERS = [stopper, keeper]
NAMES = [
    "fetch", "tcp-connect-test", "silent", "abort", "long-stop", "fail", "long-keep", "lost", "interactive", "terminal",
    "secrets", "clash", "outputs", "pair", "sized", "shared", "toolarge", "manual", "after-manual",
]
GUEST_SUBNETS = [ipaddress.ip_network("10.233.0.0/16"), ipaddress.ip_network("10.234.0.0/16")]
BLOCKED_GUEST_DESTINATIONS = ["10.99.0.1:8080", "169.254.169.254:8080", "9.9.9.9:8080", "203.0.113.9:8080", "2001:db8:1::99:8080", "10.233.0.1:7000"]
IMAGE_NAMES = ["trainer", "noagent"]
NO_GUEST_AGENT = "guest image has no gradient agent, import the gradient.guest module"
OUTPUT_BYTES = 3000000
SSH = "ssh -p 2222 -i /root/.ssh/gradient -o StrictHostKeyChecking=no -o BatchMode=yes"
TERMINAL = {"completed", "failed", "aborted"}

token = None
eval_id = None
JOBS = {}


def banner(msg):
    print(f"\n=== {msg} ===")


def query_unfinished_shared_builds_blocking_evaluations_table():
    queries = [
        "SELECT d.name, db.status, db.wanted, db.cache_available, db.probed, db.fetchable, db.substituted, "
        "db.blocking_deps, db.missing_runtime_deps, db.unneeded_outputs FROM derivation_build db "
        "JOIN derivation d ON d.id = db.derivation "
        "WHERE db.status IN (0, 1, 2, 8, 10) AND (db.wanted OR db.status IN (1, 2)) ORDER BY db.status, d.name",
        "SELECT p.name AS parent, c.name AS dependency, cb.status, cb.wanted, cb.cache_available, cb.probed, "
        "cb.fetchable, cb.blocking_deps, cb.missing_runtime_deps, cb.unneeded_outputs FROM derivation_build pb "
        "JOIN derivation p ON p.id = pb.derivation JOIN derivation_dependency e ON e.derivation = pb.derivation "
        "JOIN derivation c ON c.id = e.dependency JOIN derivation_build cb ON cb.derivation = c.id "
        "WHERE pb.wanted AND pb.status IN (0, 10) AND cb.status NOT IN (3, 7) ORDER BY p.name",
    ]
    return "\n".join(
        server.execute(f"runuser -u postgres -- psql -d gradient -c {shlex.quote(query)}")[1] for query in queries)


def fleet_tail():
    parts = ["--- unfinished shared builds ---\n" + query_unfinished_shared_builds_blocking_evaluations_table()]
    for node in WORKERS:
        parts.append(f"--- {node.name} worker journal ---\n" + node.execute(
            "journalctl -u gradient-worker --no-pager -n 60")[1])
        parts.append(f"--- {node.name} guest consoles ---\n" + node.execute(
            "for f in /run/gradient-guests/*/console.log; do tr -cd '\\11\\12\\40-\\176' < $f | tail -n 40; done")[1])
        parts.append(f"--- {node.name} guest units ---\n" + node.execute(
            f"ls -ln {GUESTS}/*/; for s in {GUESTS}/*/sockets/api.sock; do "
            "curl -s --max-time 5 --unix-socket $s http://localhost/api/v1/vm.info | jq -c .state; done; "
            "journalctl -u 'gradient-guest@*' --no-pager -n 60")[1])
        parts.append(f"--- {node.name} guest journals at failed store imports ---\n" + node.execute(
            "journalctl -u gradient-worker --no-pager | grep -A 120 'guest store import failed' | tail -n 400")[1])
    return "\n".join(parts)


def wait_for(what, check, timeout=300):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(1)
    raise Exception(f"{what}: not within {timeout}s\n{fleet_tail()}")


def api(method, path, body=None, bearer=None):
    cmd = f"curl -sS -X {method} {API}/{path}"
    if bearer or token:
        cmd += f" -H 'Authorization: Bearer {bearer or token}'"
    if body is not None:
        cmd += f" -H 'Content-Type: application/json' -d '{json.dumps(body)}'"
    reply = json.loads(server.succeed(cmd))
    assert reply.get("error") is False, f"{method} {path}: {reply.get('message')}"
    return reply["message"]


def job(name):
    return api("GET", f"exec/{JOBS[name]}")


def job_log(name, attempt=None, node=None):
    params = [f"{key}={value}" for key, value in [("attempt", attempt), ("node", node)] if value is not None]
    query = f"?{'&'.join(params)}" if params else ""
    return api("GET", f"exec/{JOBS[name]}/log{query}")["log"]


def sql(query):
    return server.succeed(f"runuser -u postgres -- psql -v ON_ERROR_STOP=1 -d gradient -At -c {shlex.quote(query)}").strip()


def get_text_after_prefix_in_each_line(log, prefix):
    return [line.removeprefix(prefix) for line in log.splitlines() if line.startswith(prefix)]


def subnet_of(address):
    return next(net for net in GUEST_SUBNETS if ipaddress.ip_address(address) in net)


def download(path, target, extra=""):
    status = server.succeed(
        f"curl -sS -o {target} -D {target}.headers -w '%{{http_code}}' {extra} "
        f"-H 'Authorization: Bearer {token}' {API}/{path}"
    )
    return status.strip(), server.succeed(f"cat {target}.headers")


def end_reasons(state):
    return [attempt["end_reason"] for attempt in state["attempts"]]


def unbuilt_image_derivations(state):
    if "image build failed" not in json.dumps(state):
        return ""
    _, roots = server.execute("cat /tmp/wanted-roots.txt")
    _, stale = server.execute("cat /tmp/wanted-stale.txt")
    _, path = server.execute("cat /tmp/wanted-path.txt")
    _, needers = server.execute("cat /tmp/wanted-needers.txt")
    return (f"--- builds wanting the first wanted bootstrap source that nothing else wants ---\n{roots}\n"
            f"--- builds in that chain with a miss older than the newest evaluation ---\n{stale}\n"
            f"--- that chain from its roots down, first sighting of each build ---\n{path}\n"
            f"--- partly held builds in that chain and who needs their missing outputs ---\n{needers}")


def watch_wanted_roots():
    held = "(cp.file_hash IS NOT NULL OR o.external_url IS NOT NULL)"
    outputs = ("(SELECT string_agg(o.name, ',' ORDER BY o.name) FROM derivation_output o "
               "LEFT JOIN cached_path cp ON cp.hash = o.hash WHERE o.derivation = d.id AND {})")
    bootstrap = ("SELECT db.derivation FROM derivation_build db JOIN derivation d ON d.id = db.derivation "
                 "WHERE d.name LIKE 'stage0-posix%' AND db.wanted")
    wants = ("p.wanted AND NOT p.fetchable AND (e.kind = 1 OR "
             "(pw.inputs_recorded AND p.probed AND NOT p.cache_available))")
    chain = (
        f"WITH RECURSIVE chain(derivation) AS ({bootstrap} UNION "
        "  SELECT e.derivation FROM chain JOIN (SELECT derivation, dependency, dependency_outputs, 0 AS kind FROM derivation_dependency UNION ALL SELECT ro.derivation, po.derivation, NULL::text[], 1 FROM derivation_output ro JOIN store_path_reference r ON r.referrer = ro.hash JOIN derivation_output po ON po.hash = r.referenced WHERE po.derivation <> ro.derivation) e ON e.dependency = chain.derivation "
        "  JOIN derivation_build p ON p.derivation = e.derivation JOIN derivation pw ON pw.id = p.derivation "
        f"  WHERE {wants}) "
    )
    stale = (
        f"{chain}SELECT d.name, db.status, db.probed, db.probed_at, db.cache_available, db.wanted, left(coalesce(("
        "  SELECT string_agg(pd.name || '{' || e.kind || ',' || p.probed || ',' || p.cache_available || '}[' "
        "         || coalesce(array_to_string(e.dependency_outputs, ','), 'every') || ']', ' ') "
        "  FROM (SELECT derivation, dependency, dependency_outputs, 0 AS kind FROM derivation_dependency UNION ALL SELECT ro.derivation, po.derivation, NULL::text[], 1 FROM derivation_output ro JOIN store_path_reference r ON r.referrer = ro.hash JOIN derivation_output po ON po.hash = r.referenced WHERE po.derivation <> ro.derivation) e JOIN derivation_build p ON p.derivation = e.derivation "
        "  JOIN derivation pd ON pd.id = e.derivation WHERE e.dependency = d.id AND p.wanted), ''), 1500) "
        "FROM chain JOIN derivation d ON d.id = chain.derivation "
        "JOIN derivation_build db ON db.derivation = chain.derivation "
        "WHERE db.probed AND db.probed_at < (SELECT max(created_at) FROM evaluation) "
        "ORDER BY db.probed_at, d.name LIMIT 40"
    )
    roots = (
        f"{chain}SELECT d.name, db.status, db.probed, db.cache_available, db.fetchable, db.unneeded_outputs, "
        f"{outputs.format(held)} AS held, {outputs.format(f'NOT ({held})')} AS missing, "
        "EXISTS (SELECT 1 FROM entry_point ep WHERE ep.derivation = d.id) AS entry_point, left(coalesce(("
        "  SELECT string_agg(DISTINCT pd.name || '{' || e.kind || ',' || p.status || ',' || p.cache_available "
        "         || ',' || p.probed || ',' || p.fetchable || '}[' "
        "         || coalesce(array_to_string(e.dependency_outputs, ','), 'every') || ']', ' ') "
        "  FROM (SELECT derivation, dependency, dependency_outputs, 0 AS kind FROM derivation_dependency UNION ALL SELECT ro.derivation, po.derivation, NULL::text[], 1 FROM derivation_output ro JOIN store_path_reference r ON r.referrer = ro.hash JOIN derivation_output po ON po.hash = r.referenced WHERE po.derivation <> ro.derivation) e JOIN derivation_build p ON p.derivation = e.derivation "
        "  JOIN derivation pd ON pd.id = e.derivation WHERE e.dependency = d.id AND p.wanted), ''), 3000) "
        "FROM chain JOIN derivation d ON d.id = chain.derivation "
        "JOIN derivation_build db ON db.derivation = chain.derivation "
        "WHERE NOT EXISTS (SELECT 1 FROM (SELECT derivation, dependency, dependency_outputs, 0 AS kind FROM derivation_dependency UNION ALL SELECT ro.derivation, po.derivation, NULL::text[], 1 FROM derivation_output ro JOIN store_path_reference r ON r.referrer = ro.hash JOIN derivation_output po ON po.hash = r.referenced WHERE po.derivation <> ro.derivation) e JOIN derivation_build p ON p.derivation = e.derivation "
        f"  JOIN derivation pw ON pw.id = p.derivation WHERE e.dependency = d.id AND {wants}) "
        "ORDER BY d.name LIMIT 40"
    )
    root_filter = (
        "NOT EXISTS (SELECT 1 FROM (SELECT derivation, dependency, dependency_outputs, 0 AS kind FROM derivation_dependency UNION ALL SELECT ro.derivation, po.derivation, NULL::text[], 1 FROM derivation_output ro JOIN store_path_reference r ON r.referrer = ro.hash JOIN derivation_output po ON po.hash = r.referenced WHERE po.derivation <> ro.derivation) e JOIN derivation_build p ON p.derivation = e.derivation "
        f"  JOIN derivation pw ON pw.id = p.derivation WHERE e.dependency = c.derivation AND {wants})"
    )
    path = (
        f"{chain}, down(derivation, depth, via, kind, outputs) AS ("
        f"  SELECT c.derivation, 0, ''::text, -1, ''::text FROM chain c WHERE {root_filter} UNION "
        "  SELECT e.dependency, dn.depth + 1, pd.name, e.kind, "
        "    coalesce(array_to_string(e.dependency_outputs, ','), 'every') FROM down dn "
        "  JOIN (SELECT derivation, dependency, dependency_outputs, 0 AS kind FROM derivation_dependency UNION ALL SELECT ro.derivation, po.derivation, NULL::text[], 1 FROM derivation_output ro JOIN store_path_reference r ON r.referrer = ro.hash JOIN derivation_output po ON po.hash = r.referenced WHERE po.derivation <> ro.derivation) e ON e.derivation = dn.derivation "
        "  JOIN chain c ON c.derivation = e.dependency JOIN derivation pd ON pd.id = dn.derivation "
        "  JOIN derivation_build p ON p.derivation = e.derivation JOIN derivation pw ON pw.id = p.derivation "
        f"  WHERE dn.depth < 10 AND {wants}) "
        "SELECT * FROM (SELECT DISTINCT ON (dn.derivation) dn.depth, dn.via, dn.kind, dn.outputs, d.name, "
        "  left(d.hash, 8), db.status, pw.inputs_recorded, db.probed, db.probed_at, db.cache_available, db.fetchable, "
        "  db.wanted, db.unneeded_outputs, (SELECT string_agg(o.name || ':' || (o.references_list IS NOT NULL)::text "
        "    || ':' || (cp.file_hash IS NOT NULL)::text, ',' ORDER BY o.name) FROM derivation_output o "
        "    LEFT JOIN cached_path cp ON cp.hash = o.hash WHERE o.derivation = d.id) AS outputs_refs_held, "
        "  (SELECT min(ev.created_at) FROM build_job bj JOIN evaluation ev ON ev.id = bj.evaluation "
        "   WHERE bj.derivation = d.id) AS first_evaluation "
        "FROM down dn JOIN derivation d ON d.id = dn.derivation JOIN derivation pw ON pw.id = d.id "
        "JOIN derivation_build db ON db.derivation = dn.derivation "
        "ORDER BY dn.derivation, dn.depth) first ORDER BY depth, name LIMIT 80"
    )
    missing = "NOT EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = o.hash AND cp.file_hash IS NOT NULL) AND o.external_url IS NULL"
    partly_held = (
        "db.probed AND NOT db.cache_available AND EXISTS (SELECT 1 FROM derivation_output h "
        "JOIN cached_path cp ON cp.hash = h.hash WHERE h.derivation = d.id AND cp.file_hash IS NOT NULL)"
    )
    needers = (
        f"{chain}SELECT d.name, o.name, n.rule, n.parent, n.kind, n.outputs, n.state FROM chain "
        "JOIN derivation d ON d.id = chain.derivation JOIN derivation_build db ON db.derivation = d.id "
        f"JOIN derivation_output o ON o.derivation = d.id AND {missing} "
        "CROSS JOIN LATERAL ("
        "  SELECT 'entry point' AS rule, '' AS parent, -1 AS kind, '' AS outputs, '' AS state "
        "  FROM entry_point ep WHERE ep.derivation = d.id UNION ALL "
        "  SELECT CASE WHEN e.kind = 0 AND pw.inputs_recorded AND p.probed AND NOT p.cache_available "
        "              AND (e.dependency_outputs IS NULL OR o.name = ANY(e.dependency_outputs)) THEN 'builder' "
        "         ELSE 'runtime' END, pd.name, e.kind, coalesce(array_to_string(e.dependency_outputs, ','), 'every'), "
        "    p.status || ',' || p.probed || ',' || p.cache_available || ',' || p.fetchable "
        "  FROM (SELECT derivation, dependency, dependency_outputs, 0 AS kind FROM derivation_dependency UNION ALL SELECT ro.derivation, po.derivation, NULL::text[], 1 FROM derivation_output ro JOIN store_path_reference r ON r.referrer = ro.hash JOIN derivation_output po ON po.hash = r.referenced WHERE po.derivation <> ro.derivation) e JOIN derivation_build p ON p.derivation = e.derivation "
        "  JOIN derivation pd ON pd.id = e.derivation JOIN derivation pw ON pw.id = e.derivation "
        "  WHERE e.dependency = d.id AND p.wanted AND NOT p.fetchable AND p.status NOT IN (4, 6, 9, 10) AND ("
        "    (e.kind = 0 AND pw.inputs_recorded AND p.probed AND NOT p.cache_available "
        "     AND (e.dependency_outputs IS NULL OR o.name = ANY(e.dependency_outputs))) "
        "    OR (e.kind = 1 AND EXISTS (SELECT 1 FROM derivation_output po "
        "        LEFT JOIN cached_path pcp ON pcp.hash = po.hash WHERE po.derivation = e.derivation "
        "        AND (pcp.file_hash IS NOT NULL OR po.references_list IS NOT NULL) "
        "        AND (coalesce(pcp.\"references\", po.references_list) IS NULL "
        "             OR string_to_array(coalesce(pcp.\"references\", po.references_list), ' ') "
        "                && ARRAY[o.hash || '-' || o.package, '/nix/store/' || o.hash || '-' || o.package]))))"
        f") n WHERE {partly_held} ORDER BY d.name, o.name LIMIT 60"
    )
    psql = "runuser -u postgres -- psql -d gradient -At"
    server.succeed(f"printf %s {shlex.quote(needers)} > /tmp/wanted-needers.sql")
    server.succeed(f"printf %s {shlex.quote(bootstrap)} > /tmp/bootstrap-wanted.sql")
    server.succeed(f"printf %s {shlex.quote(roots)} > /tmp/wanted-roots.sql")
    server.succeed(f"printf %s {shlex.quote(stale)} > /tmp/wanted-stale.sql")
    server.succeed(f"printf %s {shlex.quote(path)} > /tmp/wanted-path.sql")
    server.execute(
        f"(until {psql} -f /tmp/bootstrap-wanted.sql | grep -q .; do sleep 0.5; done; "
        f"{psql} -f /tmp/wanted-needers.sql > /tmp/wanted-needers.txt 2>&1; "
        f"{psql} -f /tmp/wanted-path.sql > /tmp/wanted-path.txt 2>&1; "
        f"{psql} -f /tmp/wanted-roots.sql > /tmp/wanted-roots.txt 2>&1; "
        f"{psql} -f /tmp/wanted-stale.sql > /tmp/wanted-stale.txt 2>&1) >/dev/null 2>&1 &"
    )


def wait_status(name, status, timeout=600):
    def check():
        state = job(name)
        ended = all(attempt["ended_at"] for attempt in state["attempts"])
        if state["status"] == status and ended:
            return state
        if state["status"] in TERMINAL and state["status"] != status:
            raise Exception(
                f"{name} ended {state['status']}, expected {status}: {json.dumps(state)}\n"
                f"{unbuilt_image_derivations(state)}\n"
                f"log:\n{job_log(name)}\n{fleet_tail()}"
            )
        return None

    return wait_for(f"{name} reaches {status}", check, timeout)


def wait_running(name, tick):
    def check():
        state = job(name)
        if state["status"] in TERMINAL:
            raise Exception(
                f"{name} ended {state['status']} before tick {tick}: {json.dumps(state)}\n{fleet_tail()}")
        return state["status"] == "running" and f"tick {tick}" in job_log(name).splitlines()

    wait_for(f"{name} runs and prints tick {tick}", check)


def last_tick(name):
    return int(get_text_after_prefix_in_each_line(job_log(name), "tick ")[-1])


def wait_started(name):
    def check():
        state = job(name)
        if state["status"] in TERMINAL:
            raise Exception(
                f"{name} ended {state['status']} before a login: {json.dumps(state)}\n{fleet_tail()}")
        return state if state["status"] == "running" else None

    return wait_for(f"{name} runs", check)


def active_guests(node):
    listing = node.succeed(
        "systemctl list-units --plain --no-legend --state=active 'gradient-guest@*.service'")
    units = [line.split()[0] for line in listing.splitlines() if line.strip()]
    return [unit for unit in units if GUEST_UNIT.fullmatch(unit)]


def guest_id(unit):
    return unit.removeprefix("gradient-guest@").removesuffix(".service")


def vm_state(node, unit):
    status, state = node.execute(
        f"curl -sf --unix-socket {GUESTS}/{guest_id(unit)}/sockets/api.sock "
        "http://localhost/api/v1/vm.info | jq -r .state")
    return state.strip() if status == 0 else None


def one_paused_guest(node):
    units = active_guests(node)
    return len(units) == 1 and vm_state(node, units[0]) == "Paused"


def guest_of_job(node, job_id):
    return node.succeed(
        f"for f in {GUESTS}/*/state.json; do "
        f"jq -e --arg id exec:{job_id} '.job.job_id == $id' $f >/dev/null && basename $(dirname $f); "
        "done; true").strip()


def guest_unit_name(guest):
    return f"gradient-guest@{guest}.service"


def get_main_pid(node, guest):
    pid = int(node.succeed(f"systemctl show -P MainPID {guest_unit_name(guest)}"))
    assert pid > 0, f"{guest_unit_name(guest)} on {node.name} has no main process"
    return pid


start_all()

banner("Phase 1: the exec workers have nested KVM")
for node in WORKERS:
    node.wait_for_unit("multi-user.target")
    status, _ = node.execute("test -c /dev/kvm")
    assert status == 0, (
        f"{node.name} has no /dev/kvm. The CI host must offer nested KVM "
        "(kvm_intel or kvm_amd loaded with nested=1)"
    )

banner("Phase 2: each worker connects with one paused warm guest")
server.wait_for_unit("gradient-server.service")
for node in WORKERS:
    node.wait_for_unit("gradient-worker.service")
    node.wait_until_succeeds(
        "journalctl -u gradient-worker --no-pager | grep -q 'handshake successful'", timeout=180)
for node in WORKERS:
    wait_for(f"{node.name} holds one paused warm guest", lambda: one_paused_guest(node))

banner("Phase 3: the programs and the image inputs wait in the upstream cache")
server.succeed(
    "nix --extra-experimental-features nix-command copy "
    "--to 'file:///srv/upstream?compression=zstd&secret-key=/etc/gradient/secrets/upstream_key' "
    f"--no-check-sigs {PROGRAMS} {TRAINER_INPUTS}"
)
server.succeed("chown -R nginx:nginx /srv/upstream")

banner("Phase 3b: the worker host reaches every address that is blocked for its guests")
IPV4_DESTINATIONS_ON_SERVER = ["10.99.0.1", "169.254.169.254", "9.9.9.9", "203.0.113.9"]
server.succeed(" && ".join(f"ip addr add {address}/32 dev eth1" for address in IPV4_DESTINATIONS_ON_SERVER))
server.succeed("ip -6 addr add 2001:db8:1::99/64 dev eth1 nodad")
server_address = server.succeed("ip -4 -o addr show dev eth1 | awk '$4 ~ /^192[.]168[.]1[.]/ { print $4; exit }'").strip().split("/")[0]
stopper.succeed(" && ".join(f"ip route add {address} via {server_address}" for address in IPV4_DESTINATIONS_ON_SERVER))
stopper.succeed("systemd-run --unit host-listener $(command -v socat) TCP-LISTEN:7000,fork,reuseaddr SYSTEM:'echo open'")
for destination in BLOCKED_GUEST_DESTINATIONS:
    host, port = destination.rsplit(":", 1)
    stopper.wait_until_succeeds(f"timeout 5 bash -c 'exec 3<>/dev/tcp/{host}/{port}'", timeout=60)

banner("Phase 4: push the repository with the exec apps")
server.wait_for_open_port(80)
token = api("POST", "auth/basic/login", {"loginname": "admin", "password": "admin_password"})
api("PUT", "projects/project/secrets/clash-key", {"value": "clash-value-1"})
server.succeed(f"{GIT} config --global init.defaultBranch main")
server.succeed(f"{GIT} config --global user.email 'nixos@localhost'")
server.succeed(f"{GIT} config --global user.name 'NixOS test'")
server.succeed(f"{GIT} init /var/lib/git/test")
server.succeed("cp /var/lib/git/flake.nix /var/lib/git/flake.lock /var/lib/git/apps.nix /var/lib/git/test/")
server.succeed("install -D -m 0644 /var/lib/git/train.yaml /var/lib/git/test/secrets/train.yaml")
server.succeed("chmod u+w /var/lib/git/test/*")
server.succeed(f"sed -i 's#\\[hash\\]#{NIXPKGS_HASH}#g' /var/lib/git/test/flake.lock")
server.succeed("echo 'exec test repository' > /var/lib/git/test/README")
server.succeed(f"{GIT} -C /var/lib/git/test add flake.nix flake.lock apps.nix secrets/train.yaml README")
server.succeed(f"{GIT} -C /var/lib/git/test commit -m 'exec apps'")
server.succeed("chown -R git:git /var/lib/git/test")

banner("Phase 5: the evaluation records every exec job")
eval_id = wait_for(
    "the task starts an evaluation",
    lambda: api("GET", "tasks/project/task").get("last_evaluation"),
)


def recorded_jobs(evaluation, names):
    status = api("GET", f"evals/{evaluation}")["status"]
    assert status not in ("Failed", "Aborted"), f"evaluation {evaluation} ended {status}"
    jobs = api("GET", f"evals/{evaluation}/exec")
    by_name = {entry["entry_point"].rsplit(".", 1)[-1]: entry["id"] for entry in jobs}
    return by_name if set(names) <= by_name.keys() else None


JOBS = wait_for("the evaluation records every exec job", lambda: recorded_jobs(eval_id, NAMES), timeout=900)
pairs = [entry for entry in api("GET", f"evals/{eval_id}/exec") if entry["entry_point"] == "apps.x86_64-linux.pair"]
assert [entry["nodes"] for entry in pairs] == [2], f"the two-node job is not listed once: {json.dumps(pairs)}"

banner("Phase 6: upcoming exec jobs raise the warm target up to maxPreWarm")
stopper.wait_until_succeeds(
    "journalctl -u gradient-worker --no-pager | grep 'warm guest target changed' | grep -q 'target=2'",
    timeout=300,
)

banner("Phase 7: a networked job resolves a name and reaches the server")
fetched = wait_status("fetch", "completed")
assert end_reasons(fetched) == ["completed"], json.dumps(fetched)
output = job_log("fetch")
assert "served to the guest" in output, f"fetch did not reach the server:\n{output}"
assert f"job={JOBS['fetch']} attempt=1" in output, f"fetch saw no job context:\n{output}"
ipv6_global_addresses_from_job_log = get_text_after_prefix_in_each_line(output, "ipv6-global ")
assert len(ipv6_global_addresses_from_job_log) == 1, f"fetch guest has zero or multiple global IPv6 addresses:\n{output}"
assert ipaddress.ip_interface(ipv6_global_addresses_from_job_log[0]).network == ipaddress.ip_network(STOPPER_IPV6_GUEST_SUBNET_CIDR), \
    f"the IPv6 address of the fetch guest is outside the IPv6 guest subnet of stopper:\n{output}"
assert get_text_after_prefix_in_each_line(output, "ipv6-link-local ") == [], f"fetch guest with a link-local IPv6 address:\n{output}"
assert get_text_after_prefix_in_each_line(output, "ipv6-gateway-ping-exit ") == ["1"], \
    f"guest fetch got a response from the IPv6 gateway, or ping failed to run:\n{output}"

banner("Phase 7a: a guest reaches the allowed server and no blocked address")
wait_status("tcp-connect-test", "completed")
connections = [line for line in job_log("tcp-connect-test").splitlines() if line.startswith(("open ", "closed "))]
assert connections == ["open web.exec.test:8080"] + [f"closed {d}" for d in BLOCKED_GUEST_DESTINATIONS], connections

banner("Phase 7b: a job reports a phase, uploads outputs and builds with its job token")
produced = wait_status("outputs", "completed")
assert end_reasons(produced) == ["completed"], json.dumps(produced)
assert [phase["name"] for phase in produced["phases"]] == ["epoch-1"], json.dumps(produced)
assert len(produced["tokens"]) == 1 and produced["tokens"][0]["revoked"], json.dumps(produced)
assert "GRJ_" not in json.dumps(produced), "the job page shows a token value"
assert len(produced["started_evaluations"]) == 1, json.dumps(produced)
assert "::gradient-phase:: epoch-1" in job_log("outputs"), job_log("outputs")

outputs = {entry["path"]: entry for entry in api("GET", f"exec/{JOBS['outputs']}/outputs")}
assert outputs.keys() == {"model/w.bin", "cli.toml", "gradient/tree.patch"}, json.dumps(outputs)
assert outputs["model/w.bin"]["size"] == OUTPUT_BYTES, json.dumps(outputs)

status, headers = download(f"exec/{JOBS['outputs']}/outputs/model/w.bin", "/tmp/w.part", "-H 'Range: bytes=0-9'")
assert status == "206", f"range download answered {status}:\n{headers}"
assert f"bytes 0-9/{OUTPUT_BYTES}" in headers, headers
assert server.succeed("stat -c %s /tmp/w.part").strip() == "10"

status, headers = download(f"exec/{JOBS['outputs']}/outputs/gradient/tree.patch", "/tmp/tree.patch")
assert status == "200", f"tree patch download answered {status}:\n{headers}"
patch = server.succeed("cat /tmp/tree.patch")
assert "+++ b/README" in patch and "+++ b/new.txt" in patch, patch
assert "w.bin" not in patch, patch

status, headers = download(f"exec/{JOBS['outputs']}/outputs/cli.toml", "/tmp/cli.toml")
assert status == "200", f"cli.toml download answered {status}:\n{headers}"
job_token = tomllib.loads(server.succeed("cat /tmp/cli.toml"))["AuthToken"]
assert job_token.startswith("GRJ_"), "the job had no job token"
status = server.succeed(
    f"curl -sS -o /dev/null -w '%{{http_code}}' -H 'Authorization: Bearer {job_token}' {API}/tasks/project/task")
assert status == "401", f"the token of the finished job answered {status}"

banner("Phase 7c: a two-node job runs on both workers and node 1 reaches the master")
pair = wait_status("pair", "completed")
pair_nodes = pair["node_jobs"]
assert [node["node"] for node in pair_nodes] == [0, 1], json.dumps(pair)
assert all(node["status"] == "completed" for node in pair_nodes), json.dumps(pair)
assert pair_nodes[0]["worker"] and pair_nodes[0]["worker"] != pair_nodes[1]["worker"], json.dumps(pair)
master_port = pair_nodes[0]["master_port"]
assert master_port and pair_nodes[1]["master_port"] == master_port, json.dumps(pair)
master, peer = pair_nodes[0]["guest_address"], pair_nodes[1]["guest_address"]
assert {subnet_of(master), subnet_of(peer)} == set(GUEST_SUBNETS), json.dumps(pair)

master_log = job_log("pair", node=0)
assert "hello from node 1 of 2" in master_log, f"node 0 heard nothing from node 1:\n{master_log}"
peer_lines = job_log("pair", node=1).splitlines()
assert f"master {master}:{master_port}" in peer_lines, f"node 1 got no master placeholders:\n{peer_lines}"
peers_line = next((line for line in peer_lines if line.startswith("peers ")), None)
assert peers_line, f"node 1 printed no GRADIENT_PEERS:\n{peer_lines}"
peers = json.loads(peers_line.removeprefix("peers "))
assert [(p["index"], p["address"], p["port"]) for p in peers] == [(0, master, master_port), (1, peer, master_port)], peers_line
for job_node in pair_nodes:
    node_job_log_text = job_log("pair", node=job_node["node"])
    global_ipv6_addresses_with_prefix_length = get_text_after_prefix_in_each_line(node_job_log_text, "ipv6-global ")
    guest_vm_ipv4_address = ipaddress.ip_address(job_node["guest_address"])
    if subnet_of(guest_vm_ipv4_address) == GUEST_SUBNETS[0]:
        stopper_ipv6_guest_subnet = ipaddress.ip_network(STOPPER_IPV6_GUEST_SUBNET_CIDR)
        guest_ipv6_address_from_ipv4_host_offset = stopper_ipv6_guest_subnet.network_address + (
            int(guest_vm_ipv4_address) - int(GUEST_SUBNETS[0].network_address))
        assert global_ipv6_addresses_with_prefix_length == [f"{guest_ipv6_address_from_ipv4_host_offset}/{stopper_ipv6_guest_subnet.prefixlen}"], \
            f"wrong IPv6 address for the node in the stopper pair:\n{node_job_log_text}"
        assert get_text_after_prefix_in_each_line(node_job_log_text, "ipv6-link-local ") == [], \
            f"link-local IPv6 address on the node for the stopper pair:\n{node_job_log_text}"
    else:
        assert global_ipv6_addresses_with_prefix_length == [], \
            f"keeper doesn't have exec.subnet.v6, but its peer node has a global IPv6 address:\n{node_job_log_text}"

cluster = sql(
    "SELECT cj.status, count(ca.id) FILTER (WHERE ca.started_at IS NOT NULL) FROM cluster_job cj "
    "LEFT JOIN cluster_attempt ca ON ca.cluster_job = cj.id "
    "WHERE cj.id IN (SELECT cluster_job FROM cluster_member WHERE exec_job IS NOT NULL) GROUP BY cj.id"
)
assert cluster == "2|1", f"expected one completed cluster job with one started attempt, got {cluster!r}"

banner("Phase 7d: a job boots cold with its own CPUs, memory and /work disk")
sized = wait_status("sized", "completed")
assert sized["guest"] == {"cpus": 2, "memory_mb": 768, "disk_mb": 256}, json.dumps(sized)
report = dict(line.split(None, 1) for line in job_log("sized").splitlines() if line.startswith(("cpus ", "memory_kb ", "work_mb ")))
assert report.get("cpus") == "2", f"sized guest CPUs: {report}"
assert 700 <= int(report["memory_kb"]) // 1024 <= 768, f"sized guest memory: {report}"
assert 200 <= int(report["work_mb"]) <= 256, f"sized guest /work disk: {report}"

banner("Phase 7e: a guest size no worker can hold waits with that size")
def unmet_guest(name):
    reason = job(name).get("waiting_reason") or {}
    return reason.get("unmet", {}).get("guest")


unmet = wait_for("toolarge waits for its guest size", lambda: unmet_guest("toolarge"))
assert unmet == {"cpus": 64, "memory_mb": 0, "disk_mb": 0}, f"toolarge waits for {unmet}"
assert job("toolarge")["attempts"] == [], json.dumps(job("toolarge"))
api("POST", f"exec/{JOBS['toolarge']}/abort")
wait_status("toolarge", "aborted", timeout=120)

banner("Phase 7f: a job with dependsOn = null waits for its run and its follower waits for the job")
waiting = job("manual")
assert waiting["status"] == "created" and waiting["depends_on"] is None, json.dumps(waiting)
assert waiting["waiting_reason"] == {"kind": "manual_start"}, json.dumps(waiting)
assert waiting["attempts"] == [], json.dumps(waiting)
follower = job("after-manual")
assert follower["status"] == "created" and follower["attempts"] == [], json.dumps(follower)
assert follower["depends_on"] == ["apps.x86_64-linux.manual"], json.dumps(follower)
api("POST", f"exec/{JOBS['manual']}/run")
wait_status("manual", "completed")
assert "started by hand" in job_log("manual"), job_log("manual")
wait_status("after-manual", "completed")

banner("Phase 7g: a job can write to the per-job mount and as the owner of a shared mount")
shared = wait_status("shared", "completed")
assert end_reasons(shared) == ["completed"], json.dumps(shared)
assert "read written" in job_log("shared"), f"The `shared` job failed to use the `scratch` mount.\n{job_log('shared')}"
assert "repos owner gradient" in job_log("shared"), job_log("shared")
assert "root file owner nobody" in job_log("shared"), job_log("shared")
assert "setuid refused" in job_log("shared"), job_log("shared")
stopper.succeed("test \"$(stat -c %U /srv/repos/probe)\" = repo-owner")

banner("Phase 8: a silent program times out")
silent = wait_status("silent", "failed")
assert end_reasons(silent) == ["timeout"], json.dumps(silent)
assert "program produced no output for 5s (maxSilent exceeded)" in job_log("silent"), job_log("silent")
wait_for("the guest of the silent job is gone", lambda: not guest_of_job(stopper, JOBS["silent"]), timeout=60)

banner("Phase 9: an aborted job stops")
wait_running("abort", 3)
abort_guest = guest_of_job(stopper, JOBS["abort"])
stopper.succeed(f"systemctl is-active {guest_unit_name(abort_guest)}")
api("POST", f"exec/{JOBS['abort']}/abort")
aborted = wait_status("abort", "aborted", timeout=120)
assert end_reasons(aborted) == ["aborted"], json.dumps(aborted)
stopper.wait_until_fails(f"systemctl is-active --quiet {guest_unit_name(abort_guest)}", timeout=60)

banner("Phase 10: a worker stopping its guests stops the guest of a running job")
wait_running("long-stop", 5)
stop_guest = guest_of_job(stopper, JOBS["long-stop"])
assert stop_guest, "no guest state names the long-stop job"
stopper.succeed(f"systemctl is-active {guest_unit_name(stop_guest)}")
stopper.succeed("systemctl restart gradient-worker.service")
stopper.wait_until_fails(f"systemctl is-active --quiet {guest_unit_name(stop_guest)}", timeout=60)

banner("Phase 11: a failing job uses its retry")
failed = wait_status("fail", "failed")
assert end_reasons(failed) == ["failed", "failed"], json.dumps(failed)
assert failed["retries_left"] == 0, json.dumps(failed)
assert "attempt 2 exits with 3" in job_log("fail", attempt=2), job_log("fail", attempt=2)

banner("Phase 12: a worker keeping its guests resumes the job, a restarted agent loses its job")
wait_running("long-keep", 5)
wait_running("lost", 5)
keep_guest = guest_of_job(keeper, JOBS["long-keep"])
lost_guest = guest_of_job(keeper, JOBS["lost"])
assert keep_guest and lost_guest, f"guests of the kept jobs: {keep_guest!r} {lost_guest!r}"
pid = get_main_pid(keeper, keep_guest)
keeper.succeed("systemctl stop gradient-worker.service")
restart = keeper.succeed(
    f"printf 'CONNECT {RESTART_AGENT_PORT}\\n' | timeout 90 socat STDIO,ignoreeof UNIX-CONNECT:{GUESTS}/{lost_guest}/sockets/vsock.sock")
assert "restarted" in restart, f"the lost guest did not restart its agent: {restart!r}"
keeper.succeed("systemctl start gradient-worker.service")
keeper.wait_until_succeeds(
    "journalctl -u gradient-worker --no-pager | grep -q 'resuming an exec job in its guest'", timeout=60)
assert get_main_pid(keeper, keep_guest) == pid, "the kept guest unit changed its main process"
wait_running("long-keep", last_tick("long-keep") + 5)
keeper.succeed("touch /srv/repos/long-keep-done")

kept = wait_status("long-keep", "completed")
assert end_reasons(kept) == ["completed"], json.dumps(kept)
lines = job_log("long-keep").splitlines()
total = last_tick("long-keep")
assert f"printed {total} ticks" in lines, f"The log for long-keep ended with {lines[-1]!r}, but the last tick is {total}"
uneven = [n for n in range(1, total + 1) if lines.count(f"tick {n}") != 1]
assert not uneven, f"ticks missing or repeated after the replay: {uneven}"
metrics = wait_for(
    "long-keep records usage metrics",
    lambda: (m := api("GET", f"exec/{JOBS['long-keep']}/metrics"))["points"] and m,
)
assert metrics["ram_max_bytes"] > 0, json.dumps(metrics)

lost = wait_status("lost", "completed")
assert end_reasons(lost) == ["lost", "completed"], json.dumps(lost)
assert lost["retries_left"] == 0, json.dumps(lost)
assert "lost the job" in (lost["attempts"][0]["message"] or ""), json.dumps(lost)

banner("Phase 13: the stopped attempt ran again without using a retry")
restarted = wait_status("long-stop", "completed")
assert end_reasons(restarted) == ["lost", "completed"], json.dumps(restarted)
assert restarted["retries_left"] == 0, json.dumps(restarted)

banner("Phase 14: SSH reaches the jobs through the gateway")
server.wait_for_open_port(2222)
public_key = server.succeed(
    "mkdir -p /root/.ssh && ssh-keygen -q -t ed25519 -N '' -f /root/.ssh/gradient && cat /root/.ssh/gradient.pub"
).strip()
api("POST", "user/ssh-keys", {"name": "vm", "public_key": public_key})

interactive = wait_started("interactive")
job_login = f"project/{JOBS['interactive']}@localhost"
assert interactive["ssh_command"].startswith(f"ssh -p 2222 project/{JOBS['interactive']}@"), json.dumps(interactive)

new_shell = "printf 'echo gateway-$((6*7)); whoami; pwd\\nexit\\n' | {ssh} -T '{login}' shell"
for login in [job_login, "project/task@localhost"]:
    lines = server.succeed(new_shell.format(ssh=SSH, login=login)).splitlines()
    assert lines[-3:] == ["gateway-42", "gradient", "/work"], f"{login}: {lines}"

worker_systems = [node.succeed("readlink -f /run/current-system").strip() for node in WORKERS]
probe = "; ".join(
    f"test -e {system} && echo visible || echo hidden"
    for system in [*worker_systems, "$(readlink -f /run/current-system)"])
lines = server.succeed(f"printf '{probe}\\nexit\\n' | {SSH} -T '{job_login}' shell").splitlines()
assert lines[-3:] == ["hidden", "hidden", "visible"], f"the guest sees the host store or not its own: {lines}"

replaced = "test -d /nix/.rw-store/upper && echo \"replaced:$(for p in $(ls /nix/.rw-store/upper); do test -e /nix/.ro-store/nix/store/$p && echo -n \" $p\"; done)\""
lines = server.succeed(f"printf '{replaced}\\nexit\\n' | {SSH} -T '{job_login}' shell").splitlines()
assert lines[-1] == "replaced:", f"the program import replaced paths of the store image: {lines}"

forward = f"{SSH} -o ExitOnForwardFailure=yes -N -f -L {{local}}:127.0.0.1:{{port}} '{job_login}' >/dev/null 2>&1"
server.succeed(forward.format(local=18080, port=8080))
served = server.succeed("curl -fsS --max-time 30 http://127.0.0.1:18080/flake.nix")
assert "apps" in served, served
listening = "until (exec 3<>/dev/tcp/127.0.0.1/9090) 2>/dev/null; do sleep 1; done; echo listening"
lines = server.succeed(f"printf '{listening}\\nexit\\n' | timeout 60 {SSH} -T '{job_login}' shell").splitlines()
assert lines[-1] == "listening", f"nothing listens on the undeclared port: {lines}"
server.succeed(forward.format(local=19090, port=9090))
server.fail("curl -fsS --max-time 5 http://127.0.0.1:19090/")
server.succeed("pkill -x ssh")

refused = server.fail(f"{SSH} '{job_login}' true 2>&1")
assert "only the command shell is supported" in refused, refused

for job_id, message in [
    ("00000000-0000-0000-0000-000000000000", "does not exist in this project"),
    (JOBS["fetch"], "the exec job is not running"),
]:
    refused = server.fail(f"{SSH} -T 'project/{job_id}@localhost' shell 2>&1 < /dev/null")
    assert message in refused, refused

account = {"username": "stranger", "password": "SecureTest123!"}
api("POST", "auth/basic/register", {**account, "name": "Stranger", "email": "stranger@gradient.local"})
stranger = api("POST", "auth/basic/login", {"loginname": account["username"], "password": account["password"]})
stranger_key = server.succeed(
    "ssh-keygen -q -t ed25519 -N '' -f /root/.ssh/stranger && cat /root/.ssh/stranger.pub").strip()
api("POST", "user/ssh-keys", {"name": "vm", "public_key": stranger_key}, bearer=stranger)
stranger_ssh = SSH.replace("/root/.ssh/gradient", "/root/.ssh/stranger")
refused = server.fail(f"{stranger_ssh} -T '{job_login}' shell 2>&1 < /dev/null")
assert "Permission denied (publickey)" in refused, refused

api("POST", f"exec/{JOBS['interactive']}/abort")
assert end_reasons(wait_status("interactive", "aborted", timeout=120)) == ["aborted"]

wait_started("terminal")
attached = server.succeed(
    f"printf 'echo attached-$((6*7))\\nexit\\n' | {SSH} -T 'project/{JOBS['terminal']}@localhost'")
assert "attached-42" in attached, attached
terminal = wait_status("terminal", "completed", timeout=120)
assert end_reasons(terminal) == ["completed"], json.dumps(terminal)
assert "attached-42" in job_log("terminal"), job_log("terminal")

banner("Phase 15: secrets reach the job masked, a name in two sources fails before dispatch")
recipient = api("GET", "projects/project/sops-recipient")
assert recipient["age"] == AGE_RECIPIENT, json.dumps(recipient)

wait_status("secrets", "completed")
output = job_log("secrets")
expected = {"[secret:api-token]": 1, "[secret:wandb-token]": 2, "[secret:lab-key]": 1}
counts = {mask: output.count(mask) for mask in expected}
assert counts == expected, f"masks {counts} in the secrets log:\n{output}"
for value in ["api-token-value-1", "s3cr3t-value", "lab-value-123"]:
    assert value not in output, f"{value} left the guest unmasked:\n{output}"
    for node, unit in [(server, "gradient-server"), (stopper, "gradient-worker")]:
        assert count_unit_lines_with_text(node, unit, value) == 0, f"{value} is in the journal of {node.name}"

clash = wait_status("clash", "failed")
assert clash["attempts"] == [], json.dumps(clash)
expected_message = f'secret "clash-key" found in two sources: project secrets, worker sops of {STOPPER_ID}'
assert clash["message"] == expected_message, json.dumps(clash)

banner("Phase 16: the workers settle on one paused warm guest")
for node in WORKERS:
    wait_for(f"{node.name} settles on one paused warm guest", lambda: one_paused_guest(node))
assert count_unit_lines_with_text(keeper, "gradient-worker", "warm guest target changed") == 0, \
    "keeper with maxPreWarm = 0 changed its warm target"

banner("Phase 17: push the custom images into a flake directory of a second repository")
watch_wanted_roots()
warm_guests = active_guests(stopper)
server.succeed(f"{GIT} init /var/lib/git/images")
server.succeed("install -D -m 0644 /var/lib/git/images.nix /var/lib/git/images/nix/flake.nix")
server.succeed("install -m 0644 -t /var/lib/git/images/nix /var/lib/git/apps.nix /var/lib/git/guest.nix /var/lib/git/trainer.nix")
server.succeed("nix --extra-experimental-features 'nix-command flakes' flake lock path:/var/lib/git/images/nix")
server.succeed(f"{GIT} -C /var/lib/git/images add nix")
server.succeed(f"{GIT} -C /var/lib/git/images commit -m 'custom images'")
server.succeed("chown -R git:git /var/lib/git/images")

images_eval = wait_for(
    "the images task starts an evaluation",
    lambda: api("GET", "tasks/project/images").get("last_evaluation"),
)
JOBS.update(wait_for(
    "the evaluation records the custom image jobs", lambda: recorded_jobs(images_eval, IMAGE_NAMES), timeout=900))

banner("Phase 18: a custom image boots cold on the worker that allows custom images")
trained = wait_status("trainer", "completed", timeout=2400)
assert end_reasons(trained) == ["completed"], json.dumps(trained)
assert trained["attempts"][0]["worker"] == STOPPER_ID, json.dumps(trained)
output = job_log("trainer")
assert "trainer" in output.splitlines(), f"the job did not run in the custom image:\n{output}"
assert "cwd /work/nix" in output, f"the program did not start in the flake directory:\n{output}"
assert set(warm_guests) <= set(active_guests(stopper)), "the custom image job took the warm guest"

banner("Phase 19: a custom image without the guest agent fails with a hint")
missing = wait_status("noagent", "failed", timeout=900)
assert end_reasons(missing) == ["failed"], json.dumps(missing)
messages = [missing["message"]] + [attempt["message"] for attempt in missing["attempts"]]
assert any(NO_GUEST_AGENT in (message or "") for message in messages), json.dumps(missing)

wait_for(
    "stopper tears the custom guests down and keeps its warm guest",
    lambda: active_guests(stopper) == warm_guests and one_paused_guest(stopper),
)
