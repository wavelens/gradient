# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
# SPDX-License-Identifier: AGPL-3.0-only
# mk.nix prepends FLAKES, RESOLVED, the topology prelude and helpers.py.
# Build order is checked by each mock daemon (BuildWithMissingInput), never across VM clocks.

def merged_journal():
    rows = []
    for w in WORKER_NODES:
        rows += [dict(e, worker=w.name) for e in daemon(w, "journal")]
    return sorted(rows, key=lambda e: e["at_us"])


def count_upstream_narinfo_requests(store_hash):
    return int(server.succeed(f"grep -c '/{store_hash}.narinfo ' /var/log/nginx/never-copy-upstream.log || true").strip() or 0)


def pct(xs, q):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(round((len(xs) - 1) * q)))] if xs else 0


def spread(xs):
    return {"p50": pct(xs, 0.5), "p95": pct(xs, 0.95), "max": max(xs or [0])}


def critical_path_ms(nodes, build_ms):
    memo = {}

    def longest(node):
        if node not in memo:
            memo[node] = build_ms.get(node, 0) + max([longest(d) for d in nodes[node]["deps"]] or [0])
        return memo[node]

    return max([longest(n) for n in nodes] or [0])


def latency_report(spec):
    nodes = RESOLVED[spec]["derivations"]
    journal = merged_journal()
    valid_at: dict[str, int] = {}
    for e in journal:
        if e["ok"] and e["op"] in ("add_to_store_nar", "build_paths_with_results"):
            for p in e["paths"]:
                valid_at.setdefault(p, e["at_us"] + e["duration_us"])
    for name, node in nodes.items():
        b = next((e for e in journal if e["op"] == "build_paths_with_results" and node["drvPath"] in e["paths"]), None)
        if b:
            for out in node["outputs"].values():
                valid_at.setdefault(out["path"], b["at_us"] + b["duration_us"])

    startable_to_dispatch: list[float] = []
    build_ms: dict[str, float] = {}
    first: int | None = None
    last = 0
    for name, node in nodes.items():
        b = next((e for e in journal if e["op"] == "build_paths_with_results" and node["drvPath"] in e["paths"]), None)
        if not b:
            continue
        inputs = [o["path"] for d in node["deps"] for o in nodes[d]["outputs"].values()]
        startable = max([valid_at.get(i, b["at_us"]) for i in inputs] or [b["at_us"]])
        startable_to_dispatch.append((b["at_us"] - startable) / 1000)
        build_ms[name] = b["duration_us"] / 1000
        first = b["at_us"] if first is None else min(first, b["at_us"])
        last = max(last, b["at_us"] + b["duration_us"])

    wall_ms = (last - (first or 0)) / 1000
    critical = critical_path_ms(nodes, build_ms)
    report = {
        "spec": spec,
        "builds": len(build_ms),
        "wall_ms": wall_ms,
        "critical_path_ms": critical,
        "overhead_factor": wall_ms / critical if critical else None,
        "startable_to_dispatch_ms": spread(startable_to_dispatch),
        "build_ms": spread(list(build_ms.values())),
        "ops": {w.name: daemon(w, "latency") for w in WORKER_NODES},
    }
    print(json.dumps(report, indent=2))
    server.succeed(f"mkdir -p /tmp/xchg-out && echo '{json.dumps(report)}' >> /tmp/xchg-out/latency.jsonl")
    for w in WORKER_NODES:
        daemon(w, "reset-journal")
    return report


start_all()
server.wait_for_unit("gradient-server.service")
for w in WORKER_NODES:
    w.wait_for_unit("gradient-daemon.service")
wait_workers_ready()
login()

e = phase("chain-3")
wait_evaluation(e, "Completed")
for n in ["c0", "c1", "c2"]:
    only_build("chain-3", n)
    assert uploaded(out_of("chain-3", n)), n
assert_clean()
latency_report("chain-3")

e = phase("diamond-fail")
wait_evaluation(e, "Failed")
assert builds_of("diamond-fail", "top") == []
only_build("diamond-fail", "right")
assert_clean()
latency_report("diamond-fail")

e = phase("cross-worker")
wait_evaluation(e, "Completed")
dep_build = builds_of("cross-worker", "dep")
top_build = builds_of("cross-worker", "top")
assert [w.name for w, _ in dep_build] == ["worker1"], dep_build
assert [w.name for w, _ in top_build] == ["worker2"], top_build
dep_out = out_of("cross-worker", "dep")
imported = min(
    e["at_us"] + e["duration_us"]
    for e in daemon(worker2, "journal")
    if e["op"] == "add_to_store_nar" and dep_out in e["paths"]
)
assert imported <= top_build[0][1]["at_us"], "worker2 built top before it had dep"
assert_clean()
latency_report("cross-worker")

e = phase("already-present")
wait_evaluation(e, "Completed")
assert all(builds_of("already-present", n) == [] for n in ["c0", "c1"])
assert_clean()
latency_report("already-present")

e = phase("upstream-cached")
wait_evaluation(e, "Completed")
assert builds_of("upstream-cached", "lib") == []
only_build("upstream-cached", "app")
assert_clean()
latency_report("upstream-cached")

e = phase("download")
wait_evaluation(e, "Completed")
assert builds_of("download", "src") == [], "a builtin:fetchurl reached the daemon instead of the worker's download"
assert uploaded(out_of("download", "src"))
only_build("download", "app")
assert_clean()
latency_report("download")

e = phase("twins")
wait_evaluation(e, "Completed")
assert all(builds_of("twins", n) == [] for n in ["lib1", "lib2"]), "a twin served upstream was rebuilt"
only_build("twins", "app1")
only_build("twins", "app2")
assert_clean()
latency_report("twins")

e = phase("upstream-partial-outputs")
wait_evaluation(e, "Completed")
assert all(builds_of("upstream-partial-outputs", n) == [] for n in ["lib1", "app1"])
lib1_drv_store_hash = drv_of("upstream-partial-outputs", "lib1").split("/")[-1].split("-")[0]
lib1_unneeded_outputs = sql(
    "SELECT db.unneeded_outputs FROM derivation_build db JOIN derivation d ON d.id = db.derivation "
    f"WHERE d.hash = '{lib1_drv_store_hash}'"
)
assert lib1_unneeded_outputs == "{man}", lib1_unneeded_outputs
assert_clean()
latency_report("upstream-partial-outputs")

e = phase("twin-builds-missing-man-output")
wait_evaluation(e, "Completed", timeout=120)
lib1_lib2_builds = [b for n in ["lib1", "lib2"] for b in builds_of("twin-builds-missing-man-output", n)]
assert len(lib1_lib2_builds) == 1, lib1_lib2_builds
assert builds_of("twin-builds-missing-man-output", "app2") == []
only_build("twin-builds-missing-man-output", "app3")
assert_clean()
latency_report("twin-builds-missing-man-output")

e = phase("dev-output-references-missing-bin")
wait_evaluation(e, "Completed", timeout=120)
assert builds_of("dev-output-references-missing-bin", "lib") == []
only_build("dev-output-references-missing-bin", "app")
lib_drv_store_hash = drv_of("dev-output-references-missing-bin", "lib").split("/")[-1].split("-")[0]
lib_unneeded_outputs = sql(
    "SELECT db.unneeded_outputs FROM derivation_build db JOIN derivation d ON d.id = db.derivation "
    f"WHERE d.hash = '{lib_drv_store_hash}'"
)
assert lib_unneeded_outputs == "{bin,dev}", lib_unneeded_outputs
assert_clean()
latency_report("dev-output-references-missing-bin")

SUBSTITUTED, COMPLETED = 7, 3
lib_store_hash = out_of("upstream-never-copy", "lib").split("/")[-1].split("-")[0]
lib_drv_hash = drv_of("upstream-never-copy", "lib").split("/")[-1].split("-")[0]
lib_derivation_build_ids_sql = (
    "SELECT db.id FROM derivation_build db JOIN derivation d ON d.id = db.derivation "
    f"WHERE d.hash = '{lib_drv_hash}'"
)
lib_upstream_holds_output_sql = (
    "SELECT count(*) FROM derivation_output o JOIN cache_upstream u ON u.id = o.verified_by_upstream "
    f"WHERE o.hash = '{lib_store_hash}' AND o.external_url IS NOT NULL AND u.never_copy_to_cache"
)
lib_upstream_checked_at_sql = (
    "SELECT n.checked_at FROM upstream_narinfo n JOIN cache_upstream u ON u.id = n.upstream "
    f"WHERE n.store_hash = '{lib_store_hash}' AND u.never_copy_to_cache"
)
e = phase("upstream-never-copy")
wait_evaluation(e, "Completed")
assert builds_of("upstream-never-copy", "lib") == []
[(builder, _)] = builds_of("upstream-never-copy", "app")
lib_build_statuses = sql(f"SELECT string_agg(status::text, ',') FROM derivation_build WHERE id IN ({lib_derivation_build_ids_sql})")
assert lib_build_statuses == str(SUBSTITUTED), lib_build_statuses
attempts = sql(f"SELECT count(*) FROM build_attempt WHERE derivation_build IN ({lib_derivation_build_ids_sql})")
assert attempts == "0", f"lib has {attempts} attempts"
assert sql(f"SELECT count(*) FROM cached_path WHERE hash = '{lib_store_hash}'") == "0", "a never-copy path entered the cache"
assert sql(lib_upstream_holds_output_sql) == "1", "the never-copy upstream does not hold lib"
assert uploaded(out_of("upstream-never-copy", "app"))
assert any(
    entry["op"] == "add_to_store_nar" and out_of("upstream-never-copy", "lib") in entry["paths"]
    for entry in daemon(builder, "journal")
), "app built without fetching lib"
server.succeed("grep -q 'GET /never-copy-upstream/nar/' /var/log/nginx/never-copy-upstream.log")
assert_clean()
latency_report("upstream-never-copy")

checked_at_before = sql(lib_upstream_checked_at_sql)
assert checked_at_before, "no stored never-copy answer for lib"
lib_narinfo_request_count_before_second_eval = count_upstream_narinfo_requests(lib_store_hash)
assert lib_narinfo_request_count_before_second_eval > 0, "lib was never asked upstream"
e = phase("never-copy-extra-entry-answer-reuse")
wait_evaluation(e, "Completed")
only_build("never-copy-extra-entry-answer-reuse", "client")
assert builds_of("never-copy-extra-entry-answer-reuse", "lib") == []
client_store_hash = out_of("never-copy-extra-entry-answer-reuse", "client").split("/")[-1].split("-")[0]
assert count_upstream_narinfo_requests(client_store_hash) > 0, "the new entry point was never probed upstream"
assert count_upstream_narinfo_requests(lib_store_hash) == lib_narinfo_request_count_before_second_eval, "lib was asked upstream again"
assert sql(lib_upstream_checked_at_sql) == checked_at_before, "the stored answer for lib was refreshed"
assert sql(lib_upstream_holds_output_sql) == "1", "lib lost its hold"
assert uploaded(out_of("never-copy-extra-entry-answer-reuse", "client"))
assert_clean()
latency_report("never-copy-extra-entry-answer-reuse")

banner("never-copy upstream lost a path")
server.succeed(f"rm /var/lib/never-copy-upstream/{lib_store_hash}.narinfo && rm -r /var/lib/never-copy-upstream/nar")
sql(f"UPDATE upstream_narinfo SET checked_at = now() - interval '2 hours' WHERE store_hash = '{lib_store_hash}'")
for w in WORKER_NODES:
    daemon(w, "forget", {"node": "upstream-never-copy/lib"})
e = phase("never-copy-held-consumer")
wait_evaluation(e, "Completed")
only_build("never-copy-held-consumer", "tool")
only_build("never-copy-held-consumer", "lib")
assert sql(lib_upstream_holds_output_sql) == "0", "the never-copy upstream still holds a path it lost"
assert uploaded(out_of("never-copy-held-consumer", "lib")), "a lost never-copy path was not copied after the rebuild"
lib_build_statuses = sql(f"SELECT string_agg(status::text, ',') FROM derivation_build WHERE id IN ({lib_derivation_build_ids_sql})")
assert lib_build_statuses == str(COMPLETED), lib_build_statuses
assert_clean()
latency_report("never-copy-held-consumer")

banner("unchanged commit")
wait_evaluation(evaluate("chain-3"), "Completed")
assert all(daemon(w, "builds") == [] for w in WORKER_NODES), "an unchanged commit rebuilt something"
assert_clean()

banner("forgotten output")
for w in WORKER_NODES:
    for n in ["c0", "c1", "c2"]:
        daemon(w, "forget", {"node": f"chain-3/{n}"})
e = phase("chain-4")
wait_evaluation(e, "Completed")
assert all(builds_of("chain-4", n) == [] for n in ["c0", "c1", "c2"]), "a forgotten output was rebuilt instead of fetched"
builder = builds_of("chain-4", "c3")
assert len(builder) == 1, builder
refetched = [
    entry
    for entry in daemon(builder[0][0], "journal")
    if entry["op"] == "add_to_store_nar" and out_of("chain-4", "c0") in entry["paths"]
]
assert refetched, "c3 built without its forgotten input c0 being fetched back"
assert_clean()
latency_report("chain-4")

banner("worker lost mid build")
e = phase("hang")
hanging = None
for _ in range(300):
    hanging = next((w for w in WORKER_NODES if "hang/c1" in daemon(w, "running")), None)
    if hanging:
        break
    server.sleep(1)
assert hanging, "c1 never started building"
survivor = next(w for w in WORKER_NODES if w is not hanging)
daemon(survivor, "outcome", {"node": "hang/c1", "outcome": "success"})
hanging.succeed("systemctl kill --signal=KILL gradient-worker && systemctl stop gradient-worker")
wait_evaluation(e, "Completed")
assert [w.name for w, entry in builds_of("hang", "c1") if entry["ok"]] == [survivor.name]
daemon(hanging, "release", {"node": "hang/c1"})
hanging.succeed("systemctl start gradient-worker")
hanging.wait_until_succeeds(
    "journalctl -u gradient-worker --no-pager --since=-120s | grep -q 'handshake successful'", timeout=timedelta(seconds=180)
)
assert_clean()
latency_report("hang")

banner("worker frozen mid build")
e = phase("frozen")
frozen = None
for _ in range(300):
    frozen = next((w for w in WORKER_NODES if "frozen/c1" in daemon(w, "running")), None)
    if frozen:
        break
    server.sleep(1)
assert frozen, "c1 never started building"
survivor = next(w for w in WORKER_NODES if w is not frozen)
daemon(survivor, "outcome", {"node": "frozen/c1", "outcome": "success"})
since = frozen.succeed("date +%s").strip()
server_since = server.succeed("date +%s").strip()
frozen.succeed("systemctl kill --signal=STOP gradient-worker")
if requires("the server's presumed-dead verdict", "distinct-upstream-workers"):
    server.wait_until_succeeds(
        f"journalctl -u gradient-server --no-pager --since=@{server_since} | grep -q 'presumed dead'", timeout=timedelta(seconds=120)
    )
wait_evaluation(e, "Completed")
frozen.succeed("systemctl kill --signal=CONT gradient-worker")
frozen.wait_until_succeeds(
    f"journalctl -u gradient-worker --no-pager --since=@{since} | grep -q 'reconnected successfully'", timeout=timedelta(seconds=120)
)
assert [w.name for w, entry in builds_of("frozen", "c1") if entry["ok"]] == [survivor.name]
daemon(frozen, "release", {"node": "frozen/c1"})
assert_clean()
latency_report("frozen")

if requires("the server restart reclaim", "distinct-upstream-workers"):
    banner("server restart mid build")
    e = phase("server-restart")
    holder = None
    for _ in range(300):
        holder = next((w for w in WORKER_NODES if "server-restart/c1" in daemon(w, "running")), None)
        if holder:
            break
        server.sleep(1)
    assert holder, "c1 never started building"
    drv_hash = drv_of("server-restart", "c1").split("/")[-1].split("-")[0]
    attempts_of_c1 = (
        "SELECT ba.outcome || ':' || coalesce(ba.reason::text, '') FROM build_attempt ba "
        "JOIN derivation_build db ON db.id = ba.derivation_build JOIN derivation d ON d.id = db.derivation "
        f"WHERE d.hash = '{drv_hash}'"
    )
    retry(lambda _: sql(attempts_of_c1) != "", timeout_seconds=120)
    since = holder.succeed("date +%s").strip()
    server.succeed("systemctl restart gradient-server.service")
    server.wait_for_unit("gradient-server.service")
    holder.wait_until_succeeds(
        f"journalctl -u gradient-worker --no-pager --since=@{since} | grep -q 'reconnected successfully'", timeout=120
    )
    daemon(holder, "release", {"node": "server-restart/c1"})
    wait_evaluation(e, "Completed")
    assert [w.name for w, _ in builds_of("server-restart", "c1")] == [holder.name], "c1 was re-queued"
    BUILT = 1
    attempts = sql(attempts_of_c1)
    assert attempts.splitlines() == [f"{BUILT}:"], attempts
    assert_clean()
    latency_report("server-restart")

e = phase("stress")
wait_evaluation(e, "Completed", timeout=900)
assert_clean()
report = latency_report("stress")
assert report["builds"] == len(RESOLVED["stress"]["derivations"]), report["builds"]

banner("replay")
nodes = RESOLVED["replay"]["derivations"]


def missing_nodes_for_entry_points(entry_points):
    missing, frontier = set(), list(entry_points)
    while frontier:
        n = frontier.pop()
        if n not in missing and not nodes[n]["present"]["cache"]:
            missing.add(n)
            frontier += nodes[n]["deps"]
    return missing


needed = missing_nodes_for_entry_points(RESOLVED["replay"]["entryPoints"])
failing = {n for n in needed if nodes[n]["build"]["outcome"] == "fail"}
blocked = set(failing)
while True:
    grown = {n for n, node in nodes.items() if set(node["deps"]) & blocked} | blocked
    if grown == blocked:
        break
    blocked = grown
required_nodes = missing_nodes_for_entry_points(n for n in RESOLVED["replay"]["entryPoints"] if n not in blocked)
e = phase("replay")
wait_evaluation(e, "Failed" if failing else "Completed", timeout=900)
by_drv = {}
for w in WORKER_NODES:
    for entry in daemon(w, "builds"):
        for p in entry["paths"]:
            by_drv.setdefault(p, []).append((w, entry))
built = {n: by_drv.get(node["drvPath"], []) for n, node in nodes.items() if not node["present"]["cache"]}
for n, builds in built.items():
    oks = [entry["ok"] for _, entry in builds]
    if n in failing:
        assert oks == [False], f"{n}: {builds}"
    elif n in blocked:
        assert builds == [], f"{n} built although a dependency failed"
    elif n in required_nodes:
        assert oks == [True], f"{n} built {oks}"
    else:
        assert oks in ([], [True]), f"{n} built {oks}"
assert_clean()
latency_report("replay")

server.copy_from_machine("/tmp/xchg-out/latency.jsonl", "")
