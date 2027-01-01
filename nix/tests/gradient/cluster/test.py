# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
# SPDX-License-Identifier: AGPL-3.0-only
# mk.nix prepends FLAKES, RESOLVED, WORKER_IDS, the topology prelude and ../scheduler/helpers.py.
# Multi-node exec jobs produce clusters from evaluations and are covered by gradient-exec. Build clusters here come from SQL seeds: members are shared builds held behind a hanging `gate`. Split evaluations come from the scheduler.

import uuid

NODES = {node.name: node for node in WORKER_NODES}


def shared_build_of(spec, node):
    drv_hash = drv_of(spec, node).split("/")[-1].split("-")[0]
    return sql(
        "SELECT db.id FROM derivation_build db JOIN derivation d ON d.id = db.derivation "
        f"WHERE d.hash = '{drv_hash}'"
    )


def wait_running(spec, node, timeout=300):
    for _ in range(timeout):
        running = [w for w in WORKER_NODES if f"{spec}/{node}" in daemon(w, "running")]
        if running:
            return running[0]
        server.sleep(1)
    raise Exception(f"{spec}/{node} never started building")


def hold_members(spec, members):
    gate = wait_running(spec, "gate")
    for _ in range(120):
        if all(shared_build_of(spec, m) for m in members):
            break
        server.sleep(1)
    for m in members:
        status = sql(f"SELECT status FROM derivation_build WHERE id = '{shared_build_of(spec, m)}'")
        assert status == "0", f"{spec}/{m} is {status} before its cluster exists"
    return gate


def seed_cluster(spec, members, same_zone, retry_budget):
    cluster = str(uuid.uuid4())
    rows = [
        "INSERT INTO cluster_job (id, status, same_zone, attempts, retry_budget, created_at, updated_at) "
        f"VALUES ('{cluster}', 0, {str(same_zone).lower()}, 0, {retry_budget}, now(), now());"
    ]
    for node, role, pin in members:
        pin_sql = f"'{pin}'" if pin else "NULL"
        rows.append(
            'INSERT INTO cluster_member (id, cluster_job, derivation_build, role, "primary", pin) '
            f"VALUES (gen_random_uuid(), '{cluster}', '{shared_build_of(spec, node)}', '{role}', false, {pin_sql});"
        )
    sql("\n".join(rows))
    return cluster


def cluster_status(cluster):
    return sql(f"SELECT status FROM cluster_job WHERE id = '{cluster}'")


def attempts_of(cluster):
    rows = sql(
        "SELECT id, coalesce(outcome::text, ''), (started_at IS NOT NULL)::text FROM cluster_attempt "
        f"WHERE cluster_job = '{cluster}' ORDER BY created_at"
    )
    return [row.split("|") for row in rows.splitlines() if row]


def seats_of(attempt):
    rows = sql(f"SELECT job_id, worker_id FROM dispatched_job WHERE cluster_attempt = '{attempt}'")
    return dict(row.split("|") for row in rows.splitlines() if row)


def member_key(spec, node):
    return f"build:{shared_build_of(spec, node)}"


def assert_no_single_member_rows(spec, members):
    keys = ", ".join(f"'{member_key(spec, m)}'" for m in members)
    singles = sql(f"SELECT count(*) FROM dispatched_job WHERE job_id IN ({keys}) AND cluster_attempt IS NULL")
    assert singles == "0", f"{singles} member rows were dispatched outside their cluster"


start_all()
server.wait_for_unit("gradient-server.service")
for w in WORKER_NODES:
    w.wait_for_unit("gradient-daemon.service")
wait_workers_ready()
login()

banner("same zone, pinned member")
e = phase("zone-pair")
gate = hold_members("zone-pair", ["m1", "m2"])
cluster = seed_cluster(
    "zone-pair",
    [("m1", "left", WORKER_IDS["worker2"]), ("m2", "right", None)],
    same_zone=True,
    retry_budget=0,
)
daemon(gate, "release", {"node": "zone-pair/gate"})
wait_evaluation(e, "Completed")
assert cluster_status(cluster) == "2", cluster_status(cluster)
[[attempt, outcome, started]] = attempts_of(cluster)
assert (outcome, started) == ("0", "true"), (outcome, started)
seats = seats_of(attempt)
assert seats == {
    member_key("zone-pair", "m1"): WORKER_IDS["worker2"],
    member_key("zone-pair", "m2"): WORKER_IDS["worker1"],
}, seats
assert_no_single_member_rows("zone-pair", ["m1", "m2"])
for name in ["worker1", "worker2"]:
    NODES[name].succeed(
        f"journalctl -u gradient-worker --no-pager | grep 'cluster started' | grep {attempt}"
        f" | grep {WORKER_IDS['worker1']} | grep -q {WORKER_IDS['worker2']}"
    )
assert count_unit_lines_with_text(NODES["worker3"], "gradient-worker", attempt) == 0, "worker3 took part in the attempt"
assert_clean()

banner("member lost mid attempt")
e = phase("kill-pair")
gate = hold_members("kill-pair", ["k1", "k2"])
cluster = seed_cluster("kill-pair", [("k1", "left", None), ("k2", "right", None)], same_zone=False, retry_budget=2)
daemon(gate, "release", {"node": "kill-pair/gate"})
victim = wait_running("kill-pair", "k1")
holder = wait_running("kill-pair", "k2")
assert victim is not holder, "both members ran on one worker"
# A build reads its outcome when it starts: the hanging first attempt stays hung, every retry succeeds.
for w in WORKER_NODES:
    if w is not victim:
        for n in ["k1", "k2"]:
            daemon(w, "outcome", {"node": f"kill-pair/{n}", "outcome": "success"})
[[first, _, _]] = attempts_of(cluster)
victim.succeed("systemctl kill --signal=KILL gradient-worker && systemctl stop gradient-worker")
for _ in range(180):
    if sql(f"SELECT finished_at IS NOT NULL FROM cluster_attempt WHERE id = '{first}'") == "t":
        break
    server.sleep(1)
else:
    raise Exception(f"attempt {first} stayed open after its member was lost")
assert sql(f"SELECT count(*) FROM dispatched_job WHERE cluster_attempt = '{first}' AND finished_at IS NULL") == "0"
wait_evaluation(e, "Completed", timeout=600)
assert cluster_status(cluster) == "2", cluster_status(cluster)
assert sql(f"SELECT attempts FROM cluster_job WHERE id = '{cluster}'") == "2"
attempts = attempts_of(cluster)
assert len(attempts) == 2, attempts
assert attempts[0][0] == first and attempts[0][1] in ("1", "3"), attempts[0]
assert attempts[1][1:] == ["0", "true"], attempts[1]
assert sql(f"SELECT count(*) FROM cluster_attempt WHERE cluster_job = '{cluster}' AND finished_at IS NULL") == "0"
seats = seats_of(attempts[1][0])
assert len(set(seats.values())) == 2, seats
assert WORKER_IDS[victim.name] not in seats.values(), seats
assert_no_single_member_rows("kill-pair", ["k1", "k2"])
daemon(victim, "release", {"node": "kill-pair/k1"})
victim.succeed("systemctl start gradient-worker")
victim.wait_until_succeeds(
    "journalctl -u gradient-worker --no-pager --since=-180s | grep -q 'handshake successful'", timeout=timedelta(seconds=180)
)
assert_clean()


def entry_points_of(evaluation):
    return sql(f"SELECT eval FROM entry_point WHERE evaluation = '{evaluation}' ORDER BY eval")


def predict_a_gain(task_name, package_count=12):
    task = sql(f"SELECT id FROM task WHERE name = '{task_name}'")
    alone_ms = 3000.0 + package_count * 100000 / 4
    sql(
        f"DELETE FROM eval_task_cost WHERE task = '{task}';\n"
        "INSERT INTO eval_task_cost (task, worker_count, recent_eval_ms, evaluations_since_chosen) "
        f"VALUES ('{task}', 1, ARRAY[{alone_ms}, {alone_ms}], 0);\n"
        f"DELETE FROM eval_set_cost WHERE task = '{task}';\n"
        f"DELETE FROM eval_subtree_cost WHERE task = '{task}';\n"
        "INSERT INTO eval_set_cost (id, task, path, startup_ms, peak_rss_mb, samples, updated_at) "
        f"VALUES (gen_random_uuid(), '{task}', ARRAY['packages', 'x86_64-linux'], 3000, 64, 1, now() AT TIME ZONE 'UTC');\n"
        "INSERT INTO eval_subtree_cost (id, task, path, attrs, ms_per_attr, samples, updated_at) "
        f"SELECT gen_random_uuid(), '{task}', ARRAY['packages', 'x86_64-linux', 'p' || i], 1, 100000, 1, "
        f"now() AT TIME ZONE 'UTC' FROM generate_series(0, {package_count - 1}) AS i;"
    )
    return alone_ms


def task_evaluation_time_figures(task_name):
    rows = sql(
        "SELECT c.worker_count, c.recent_eval_ms[1] FROM eval_task_cost c JOIN task t ON t.id = c.task "
        f"WHERE t.name = '{task_name}' AND cardinality(c.recent_eval_ms) > 0 ORDER BY c.worker_count"
    )
    times = {int(workers): float(ms) for workers, ms in (row.split("|") for row in rows.splitlines())}
    workers = max(times)
    return (times[1], workers, times[workers]) if workers > 1 else (times[1], 0, 0.0)


def set_task_evaluation_times(task_name, alone_ms, worker_count, split_ms):
    task = sql(f"SELECT id FROM task WHERE name = '{task_name}'")
    sql(
        f"DELETE FROM eval_task_cost WHERE task = '{task}';\n"
        "INSERT INTO eval_task_cost (task, worker_count, recent_eval_ms, evaluations_since_chosen) "
        f"VALUES ('{task}', 1, ARRAY[{alone_ms}, {alone_ms}], 0), "
        f"('{task}', {worker_count}, ARRAY[{split_ms}, {split_ms}], 0);"
    )
    assert task_evaluation_time_figures(task_name) == (alone_ms, worker_count, split_ms)


def count_worker_jobs(evaluation):
    return int(sql(f"SELECT count(*) FROM dispatched_job WHERE evaluation_id = '{evaluation}' AND kind = 0"))


banner("split evaluation")
assert sql("SELECT multi_node_evaluation FROM task WHERE name = 'split-flake'") == "t"
standalone = phase("split-flake")
wait_evaluation(standalone, "Completed", timeout=600)
assert sql(f"SELECT count(*) FROM eval_split WHERE evaluation = '{standalone}'") == "0"
predict_a_gain("split-flake")
wait_workers_ready()
split = evaluate("split-flake")
wait_evaluation(split, "Completed", timeout=600)
members = count_worker_jobs(split)
assert members >= 2, f"the split evaluation ran on {members} eval jobs"
assert sql(f"SELECT count(*) FROM eval_split WHERE evaluation = '{split}'") == "1"
assert sql(f"SELECT count(*) FROM eval_shard WHERE evaluation = '{split}'") != "0"
assert sql(f"SELECT count(*) FROM eval_shard WHERE evaluation = '{split}' AND state IN (0, 1)") == "0"
assert entry_points_of(split) == entry_points_of(standalone), (entry_points_of(split), entry_points_of(standalone))
assert_clean()


def package_entries_text(evaluation):
    return sql(
        "SELECT e.eval || ' ' || d.hash || ' ' || d.name FROM entry_point e JOIN derivation d ON d.id = e.derivation "
        f"WHERE e.evaluation = '{evaluation}' ORDER BY 1"
    )


def publish_changed_file_and_evaluate(spec):
    work, repo = f"/tmp/spec-{spec}", f"/var/lib/git/{repo_of(spec)}"
    server.succeed(
        f"echo {uuid.uuid4()} > {work}/revision && git -C {work} add -A"
        f" && git -C {work} -c user.email=t@t -c user.name=t commit -qm revision"
        f" && git -C {work} push -q {repo} HEAD"
    )
    return evaluate(spec)


def shard_entries_text(evaluation):
    return sql(
        "SELECT seq, state, attempts, coalesce(cardinality(children), 0), coalesce(taken_job, ''), "
        "round(extract(epoch FROM taken_at - created_at) * 1000), round(extract(epoch FROM finished_at - taken_at) * 1000) "
        f"FROM eval_shard WHERE evaluation = '{evaluation}' ORDER BY seq"
    )


def evaluation_duration_seconds(evaluation):
    return sql(
        "SELECT round(extract(epoch FROM max(finished_at) - min(dispatched_at))::numeric, 1) FROM dispatched_job "
        f"WHERE evaluation_id = '{evaluation}' AND kind = 0"
    )


# Companions that fetch the source late can't find the remaining shards without this trigger. The primary can complete all shards within a few milliseconds after the common work. This trigger can keep the remaining shards in the queue until a companion can get one.
def install_two_worker_trigger():
    sql(
        "CREATE FUNCTION skip_primary_third_shard_without_companion() RETURNS trigger LANGUAGE plpgsql AS $$\n"
        "DECLARE primary_job text := 'eval:' || NEW.evaluation;\n"
        "BEGIN\n"
        "  IF NEW.taken_job = primary_job\n"
        "    AND (SELECT count(*) FROM eval_shard WHERE evaluation = NEW.evaluation AND taken_job = primary_job) >= 2\n"
        "    AND NOT EXISTS (SELECT FROM eval_shard WHERE evaluation = NEW.evaluation AND taken_job LIKE primary_job || ':%')\n"
        "  THEN RETURN NULL; END IF;\n"
        "  RETURN NEW;\n"
        "END $$;\n"
        "CREATE TRIGGER skip_primary_third_shard_without_companion BEFORE UPDATE ON eval_shard FOR EACH ROW\n"
        "WHEN (OLD.state = 0 AND NEW.state = 1) EXECUTE FUNCTION skip_primary_third_shard_without_companion();"
    )


def assert_split_eval_complete(evaluation, expected):
    print(f"evaluated in {evaluation_duration_seconds(evaluation)} s, shards (seq, state, attempts, children, job, wait ms, run ms):")
    print(shard_entries_text(evaluation))
    unfinished = sql(f"SELECT count(*) FROM eval_shard WHERE evaluation = '{evaluation}' AND state NOT IN (2, 4)")
    assert unfinished == "0", f"{unfinished} shards remain unevaluated"
    members = int(sql(
        f"SELECT count(DISTINCT taken_job) FROM eval_shard WHERE evaluation = '{evaluation}' AND state = 2"
    ))
    assert members >= 2, f"only {members} member evaluated shards"
    assert package_entries_text(evaluation) == expected, package_entries_text(evaluation)
    errors = sql(f"SELECT message FROM evaluation_message WHERE evaluation = '{evaluation}' AND level = 0")
    assert errors == "", errors


def test_kill_worker_during_split_evaluation(spec, expected, lost_member):
    wait_workers_ready()
    evaluation = publish_changed_file_and_evaluate(spec)
    pattern = f"eval:{evaluation}" if lost_member == "primary" else f"eval:{evaluation}:%"
    running = f"SELECT taken_job FROM eval_shard WHERE evaluation = '{evaluation}' AND state = 1 AND taken_job LIKE"
    for _ in range(120):
        job = sql(f"{running} '{pattern}' ORDER BY seq LIMIT 1")
        if job:
            break
        server.sleep(1)
    else:
        raise Exception(f"the {lost_member} never evaluated a shard")
    worker_id = sql(f"SELECT worker_id FROM dispatched_job WHERE job_id = '{job}' AND finished_at IS NULL")
    victim = next(node for node in WORKER_NODES if WORKER_IDS[node.name] == worker_id)
    victim.succeed("systemctl kill --signal=KILL gradient-worker && systemctl stop gradient-worker")
    print(f"killed {victim.name}, the {lost_member}")
    wait_evaluation(evaluation, "Completed", timeout=600)
    assert_split_eval_complete(evaluation, expected)
    retaken = sql(
        f"SELECT count(*) FROM eval_shard WHERE evaluation = '{evaluation}' AND (state = 4 OR attempts > 0)"
    )
    assert retaken != "0", f"no other worker took over a shard of the lost {lost_member}"
    since = victim.succeed("date +%s").strip()
    victim.succeed("systemctl start gradient-worker")
    victim.wait_until_succeeds(
        f"journalctl -u gradient-worker --no-pager --since=@{since} | grep -q 'handshake successful'",
        timeout=timedelta(seconds=180),
    )


def stop_worker_services(nodes):
    for node in nodes:
        node.succeed("systemctl kill --signal=KILL gradient-worker && systemctl stop gradient-worker")


def start_workers_until_connected(nodes):
    since = {node.name: node.succeed("date +%s").strip() for node in nodes}
    for node in nodes:
        node.succeed("systemctl start --no-block gradient-worker")
    for node in nodes:
        node.wait_until_succeeds(
            f"journalctl -u gradient-worker --no-pager --since=@{since[node.name]} | grep -q 'handshake successful'",
            timeout=timedelta(seconds=180),
        )


def test_kill_all_workers_until_no_retries(spec, expected):
    wait_workers_ready()
    evaluation = publish_changed_file_and_evaluate(spec)
    for lost_attempts in range(3):
        for _ in range(180):
            attempt = sql(
                "SELECT d.cluster_attempt FROM dispatched_job d JOIN eval_shard s ON s.taken_job = d.job_id "
                f"WHERE d.evaluation_id = '{evaluation}' AND d.finished_at IS NULL AND s.evaluation = d.evaluation_id "
                "AND s.state = 1 AND d.cluster_attempt IS NOT NULL LIMIT 1"
            )
            if attempt:
                break
            server.sleep(1)
        else:
            raise Exception(f"no split evaluation after {lost_attempts} lost attempts")
        cluster = sql(f"SELECT cluster_job FROM cluster_attempt WHERE id = '{attempt}'")
        workers = seats_of(attempt).values()
        nodes = [node for node in WORKER_NODES if WORKER_IDS[node.name] in workers]
        print(f"attempt {attempt}: all of {len(workers)} workers get lost")
        stop_worker_services(nodes)
        for _ in range(180):
            if sql(f"SELECT finished_at IS NOT NULL FROM cluster_attempt WHERE id = '{attempt}'") == "t":
                break
            server.sleep(1)
        else:
            raise Exception(f"attempt {attempt} stayed open after the loss of all workers")
        sql(f"UPDATE cluster_job SET dissolve_after = dissolve_after + interval '1 hour' WHERE id = '{cluster}'")
        start_workers_until_connected(nodes)
    wait_evaluation(evaluation, "Completed", timeout=600)
    assert [cluster_status(cluster), len(attempts_of(cluster))] == ["3", 3], (cluster_status(cluster), attempts_of(cluster))
    single_worker_jobs = sql(
        "SELECT job_id, outcome FROM dispatched_job "
        f"WHERE evaluation_id = '{evaluation}' AND kind = 0 AND cluster_attempt IS NULL"
    )
    print(f"jobs on one worker after the split: {single_worker_jobs}")
    assert {row.split("|")[0] for row in single_worker_jobs.splitlines()} == {f"eval:{evaluation}"}, single_worker_jobs
    assert package_entries_text(evaluation) == expected, package_entries_text(evaluation)
    errors = sql(f"SELECT message FROM evaluation_message WHERE evaluation = '{evaluation}' AND level = 0")
    assert errors == "", errors


banner("split evaluation with the results of one worker")
slow = "slow-split-worker-loss"
standalone = phase(slow)
wait_evaluation(standalone, "Completed", timeout=600)
assert sql(f"SELECT count(*) FROM eval_split WHERE evaluation = '{standalone}'") == "0"
expected = package_entries_text(standalone)
assert len(expected.splitlines()) == 24, expected
print(f"one worker: {evaluation_duration_seconds(standalone)} s")
wait_workers_ready()
predict_a_gain(slow, 24)
split = publish_changed_file_and_evaluate(slow)
wait_evaluation(split, "Completed", timeout=600)
assert_split_eval_complete(split, expected)
figures = task_evaluation_time_figures(slow)
print(f"independent packages (ms on one worker, workers, ms of the split): {figures}")
assert figures[1] >= 2 and figures[2] > float(evaluation_duration_seconds(split)) * 1000, figures

for lost_member in ["companion", "primary"]:
    banner(f"{lost_member} lost during a split evaluation")
    set_task_evaluation_times(slow, 60000, 3, 10000)
    test_kill_worker_during_split_evaluation(slow, expected, lost_member)

banner("all workers lost until a split evaluation has no retries left")
set_task_evaluation_times(slow, 60000, 3, 10000)
test_kill_all_workers_until_no_retries(slow, expected)
figures = task_evaluation_time_figures(slow)
print(f"split without retries left (ms on one worker, workers, ms of the split): {figures}")
assert figures[1] == 3 and figures[2] > 60000, figures
after_failed_split = publish_changed_file_and_evaluate(slow)
wait_evaluation(after_failed_split, "Completed", timeout=600)
assert package_entries_text(after_failed_split) == expected
assert_clean()

banner("server crash during an evaluation on one worker")
predict_a_gain(slow, 24)
set_task_evaluation_times(slow, 10000, 3, 30000)
wait_workers_ready()
after_crash = publish_changed_file_and_evaluate(slow)
for _ in range(180):
    saved_entry_points = len(entry_points_of(after_crash).splitlines())
    if saved_entry_points:
        break
    server.sleep(1)
print(f"server crash after {saved_entry_points} of {len(expected.splitlines())} saved entry points")
assert 0 < saved_entry_points < len(expected.splitlines()), saved_entry_points
server.succeed("systemctl kill --signal=KILL gradient-server.service; systemctl restart gradient-server.service")
login()
wait_evaluation(after_crash, "Completed", timeout=600)
assert count_worker_jobs(after_crash) == 1, "the evaluation started again after the server crash"
assert package_entries_text(after_crash) == expected
assert_clean()

banner("packages with common work stay on one worker")
common = "repeated-slow-work"
first = phase(common)
wait_evaluation(first, "Completed", timeout=600)
expected = package_entries_text(first)
second = publish_changed_file_and_evaluate(common)
wait_evaluation(second, "Completed", timeout=600)
assert [count_worker_jobs(first), count_worker_jobs(second)] == [1, 1]
_, workers, _ = task_evaluation_time_figures(common)
assert workers == 0, workers

install_two_worker_trigger()
alone_ms = predict_a_gain(common)
wait_workers_ready()
forced = publish_changed_file_and_evaluate(common)
wait_evaluation(forced, "Completed", timeout=600)
assert_split_eval_complete(forced, expected)
figures = task_evaluation_time_figures(common)
print(f"common work (ms on one worker, workers, ms of the split): {figures}")
assert figures[0] == alone_ms, f"the split changed the time on one worker: {alone_ms} -> {figures[0]}"
assert figures[1] >= 2 and figures[2] > float(evaluation_duration_seconds(forced)) * 1000, figures

predict_a_gain(common)
set_task_evaluation_times(common, 10000, 3, 30000)
wait_workers_ready()
after_slower = publish_changed_file_and_evaluate(common)
wait_evaluation(after_slower, "Completed", timeout=600)
assert count_worker_jobs(after_slower) == 1, "a split that was measured as slower was repeated"
assert package_entries_text(after_slower) == expected

predict_a_gain(common)
set_task_evaluation_times(common, 60000, 3, 10000)
wait_workers_ready()
after_faster = publish_changed_file_and_evaluate(common)
wait_evaluation(after_faster, "Completed", timeout=600)
assert count_worker_jobs(after_faster) >= 2, "A split that the scheduler measured as faster was not repeated"
assert_split_eval_complete(after_faster, expected)
assert_clean()
