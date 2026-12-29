# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
# SPDX-License-Identifier: AGPL-3.0-only
"""One function per subcommand. Each is a query plus plain-text formatting."""

from __future__ import annotations

import sqlite3

from .db import table_exists

EVALUATION_STATUS = {
    0: "Queued",
    1: "EvaluatingFlake",
    2: "EvaluatingDerivation",
    3: "Building",
    4: "Waiting",
    5: "Completed",
    6: "Failed",
    7: "Aborted",
    8: "Fetching",
}

BUILD_STATUS = {
    0: "Created",
    1: "Queued",
    2: "Building",
    3: "Completed",
    4: "FailedPermanent",
    5: "Aborted",
    6: "DependencyFailed",
    7: "Substituted",
    8: "FailedTransient",
    9: "FailedTimeout",
    10: "Skipped",
}

ATTEMPT_REASON = {
    0: "SubstituteUnavailable",
    1: "Oom",
    2: "DiskFull",
    3: "Network",
    4: "BuilderCrash",
    5: "BuilderNonzero",
    6: "WallClockTimeout",
    7: "SilentTimeout",
    8: "InputsUnavailable",
}

# derivation_build.status values that are not a terminal outcome, so an
# evaluation sitting on one of these is waiting rather than finished.
NON_TERMINAL_BUILD_STATUS = (0, 1, 2, 8)

# These columns give `why_stuck` the data to reproduce the queue gate. A build with
# build_job can enter the queue with wanted set and one of two paths open.
# cache_available and at least one output row form the cache path. inputs recorded,
# probed with the answer still valid, no blocking deps and the .drv file plus all input
# sources in the cache form the source build path.
GATE_COLUMNS = (
    "d.inputs_recorded",
    "db.blocking_deps",
    "db.cache_available",
    "db.wanted",
    "db.probed",
    "db.probed_at",
    "EXISTS (SELECT 1 FROM derivation_output o WHERE o.derivation = db.derivation) AS has_output",
    "EXISTS (SELECT hash FROM cached_path WHERE hash = d.hash"
    "        UNION ALL SELECT hash FROM derivation_text WHERE hash = d.hash) AS drv_is_stored",
    "(SELECT count(*) FROM derivation_input_source s WHERE s.derivation = db.derivation"
    "   AND NOT EXISTS (SELECT hash FROM cached_path WHERE hash = s.hash"
    "                   UNION ALL SELECT hash FROM derivation_text WHERE hash = s.hash))"
    " AS uncached_input_source_count",
)


def _lines(rows: list[str]) -> str:
    return "\n".join(rows)


def summary(conn: sqlite3.Connection) -> str:
    meta = conn.execute("SELECT * FROM report_meta").fetchone()
    ev = conn.execute("SELECT * FROM evaluation").fetchone()

    commit = f" (commit {meta['gradient_commit_hash']})" if meta["gradient_commit_hash"] else ""
    out = [
        f"report schema {meta['schema_version']} from Gradient {meta['gradient_version']}{commit}",
        f"generated {meta['generated_at']}",
        "",
    ]

    if ev is None:
        out.append("no evaluation row in this report")
        return _lines(out)

    status = EVALUATION_STATUS.get(ev["status"], str(ev["status"]))
    out += [
        f"evaluation {ev['id']}  status {status}",
        f"  created  {ev['created_at']}",
        f"  fetch    {ev['fetch_started_at']}",
        f"  flake    {ev['eval_flake_started_at']}",
        f"  drv      {ev['eval_drv_started_at']}",
        f"  building {ev['building_started_at']}",
        f"  finished {ev['finished_at']}",
    ]

    # A terminal status with no finish time is a real anomaly, not a display
    # quirk: something ended the evaluation without settling it.
    if status in ("Completed", "Failed", "Aborted") and not ev["finished_at"]:
        out.append("  ! terminal status with no finished_at")

    counts = conn.execute(
        "SELECT status, count(*) AS n FROM derivation_build GROUP BY status ORDER BY n DESC"
    ).fetchall()
    if counts:
        out += ["", "builds by status:"]
        out += [
            f"  {BUILD_STATUS.get(r['status'], r['status']):<18} {r['n']}" for r in counts
        ]

    reasons = conn.execute(
        "SELECT reason, count(*) AS n FROM build_attempt WHERE reason IS NOT NULL "
        "GROUP BY reason ORDER BY n DESC"
    ).fetchall()
    if reasons:
        out += ["", "failure reasons:"]
        out += [
            f"  {ATTEMPT_REASON.get(r['reason'], r['reason']):<22} {r['n']}" for r in reasons
        ]

    if table_exists(conn, "message_timing"):
        out += _message_timing_lines(conn)

    if table_exists(conn, "dispatched_job_phase"):
        out += _input_commit_to_build_start_lines(conn)

    out += ["", manifest(conn)]
    return _lines(out)


BUILD_PHASE = 10
LAST_INPUT_COMMIT_WAIT_PHASE = 19


def _input_commit_to_build_start_lines(conn: sqlite3.Connection) -> list[str]:
    gaps = [
        r["gap"]
        for r in conn.execute(
            "SELECT min(CASE WHEN phase = ? THEN start_ms END) "
            "- max(CASE WHEN phase = ? THEN end_ms END) AS gap "
            "FROM dispatched_job_phase WHERE phase IN (?, ?) "
            "GROUP BY dispatched_job HAVING count(DISTINCT phase) = 2",
            (BUILD_PHASE, LAST_INPUT_COMMIT_WAIT_PHASE, BUILD_PHASE, LAST_INPUT_COMMIT_WAIT_PHASE),
        )
    ]
    if not gaps:
        return []
    return [
        "",
        "input committed -> dependent's build started:",
        f"  n={len(gaps)} mean={sum(gaps) / len(gaps):.1f}ms max={max(gaps)}ms",
    ]


def _message_timing_lines(conn: sqlite3.Connection) -> list[str]:
    if conn.execute("SELECT 1 FROM message_timing LIMIT 1").fetchone() is None:
        return []
    out: list[str] = []
    for heading, metric in (
        ("graph writer time by message kind:", "graph.transaction_ms"),
        ("scheduler time by message kind:", "scheduler.message_ms"),
    ):
        rows = conn.execute(
            "SELECT message_kind, sum(count) AS n, sum(sum) AS total, max(max) AS peak "
            "FROM message_timing WHERE metric = ? "
            "GROUP BY message_kind ORDER BY total DESC LIMIT 15",
            (metric,),
        ).fetchall()
        if rows:
            out += ["", heading]
            out += [
                f"  {r['message_kind']:<18} n={r['n']} total={r['total']:.0f}ms "
                f"mean={r['total'] / r['n']:.1f}ms max={r['peak']:.0f}ms"
                for r in rows
            ]
    abandoned = conn.execute(
        "SELECT COALESCE(sum(count), 0) FROM message_timing "
        "WHERE metric = 'scheduler.abandoned_dispatch_claims'"
    ).fetchone()[0]
    out += ["", f"abandoned claims: {abandoned}"]
    return out


def manifest(conn: sqlite3.Connection) -> str:
    rows = conn.execute(
        'SELECT "table", rows_included, rows_available, filter FROM report_manifest '
        'ORDER BY "table"'
    ).fetchall()
    out = ["contents:"]
    for r in rows:
        complete = r["rows_included"] == r["rows_available"] and r["filter"] == "none"
        note = "" if complete else f"  ({r['filter']})"
        out.append(
            f"  {r['table']:<24} {r['rows_included']:>6} of {r['rows_available']}{note}"
        )
    return _lines(out)


def timeline(conn: sqlite3.Connection) -> str:
    events: list[tuple[str, str]] = []

    for r in conn.execute("SELECT at, phase, event, worker_id FROM phase_event"):
        events.append((r["at"] or "", f"phase {r['phase']} event {r['event']} worker {r['worker_id']}"))

    for r in conn.execute(
        "SELECT queued_at, dispatched_at, finished_at, worker_id FROM dispatched_job"
    ):
        for label, at in (
            ("queued", r["queued_at"]),
            ("dispatched", r["dispatched_at"]),
            ("finished", r["finished_at"]),
        ):
            if at:
                events.append((at, f"job {label} on {r['worker_id']}"))

    for r in conn.execute(
        "SELECT build_started_at, build_finished_at, outcome, reason FROM build_attempt"
    ):
        if r["build_started_at"]:
            events.append((r["build_started_at"], "attempt started"))
        if r["build_finished_at"]:
            reason = ATTEMPT_REASON.get(r["reason"], "")
            events.append(
                (r["build_finished_at"], f"attempt finished outcome {r['outcome']} {reason}".strip())
            )

    events.sort(key=lambda e: e[0])
    return _lines([f"{at}  {what}" for at, what in events]) or "no timed events"


def why_stuck(conn: sqlite3.Connection) -> str:
    """List the closed gates and the dependencies that keep those gates closed for each
    shared build that this evaluation drove and that did not reach a terminal state."""
    placeholders = ", ".join("?" for _ in NON_TERMINAL_BUILD_STATUS)
    # Shared builds with a `build_job` of this evaluation's. The rest of the export is
    # their dependency boundary: evidence about this evaluation's work, not work
    # of its own.
    shared_builds = conn.execute(
        f"SELECT db.id, db.derivation, db.status, d.name, {', '.join(GATE_COLUMNS)} "
        f"FROM derivation_build db LEFT JOIN derivation d ON d.id = db.derivation "
        f"WHERE db.status IN ({placeholders}) "
        f"  AND EXISTS (SELECT 1 FROM build_job bj WHERE bj.derivation = db.derivation "
        f"              AND bj.evaluation = (SELECT evaluation FROM report_meta))",
        NON_TERMINAL_BUILD_STATUS,
    ).fetchall()

    if not shared_builds:
        return "no build is waiting: every build reached a terminal state"

    out = []
    for a in shared_builds:
        build_from_source_closed_reasons = []
        if not a["inputs_recorded"]:
            build_from_source_closed_reasons.append("inputs_recorded")
        if not a["probed"]:
            build_from_source_closed_reasons.append(
                "probed: the upstream probe has not answered, so nothing below is wanted"
            )
        elif a["probed_at"] is None:
            build_from_source_closed_reasons.append(
                "probed_at: a later evaluation withdrew the probe answer"
            )
        if a["blocking_deps"]:
            build_from_source_closed_reasons.append(f"blocking_deps = {a['blocking_deps']}")
        if not a["drv_is_stored"]:
            build_from_source_closed_reasons.append(".drv file not in the cache")
        if a["uncached_input_source_count"]:
            build_from_source_closed_reasons.append(
                f"{a['uncached_input_source_count']} input sources not in the cache"
            )

        can_use_cached_output = a["cache_available"] and a["has_output"]
        blocked = [] if a["wanted"] else ["wanted"]
        if not can_use_cached_output:
            blocked += build_from_source_closed_reasons

        label = a["name"] or a["derivation"]
        status = BUILD_STATUS.get(a["status"], a["status"])
        if blocked:
            out.append(f"{label}: {status}, waiting on {', '.join(blocked)}")
        else:
            out.append(f"{label}: {status}, every gate open")

        # A dependency that is not fetchable is exactly what holds `blocking_deps`
        # above zero, terminal-success or not, so it is listed alongside the
        # non-terminal ones. Both joins are LEFT: an inner join on `derivation`
        # drops an edge whose far end the file does not carry, which turns "this
        # export is too narrow to answer you" into a count with nothing under it.
        for dep in conn.execute(
            "SELECT dd.dependency AS id, d.id AS derivation_row, d.name, d.inputs_recorded, "
            "       d.unrecorded_input_closure_count, b.derivation AS build_row, b.status, "
            "       b.fetchable, EXISTS (SELECT 1 FROM derivation_output o "
            "                            WHERE o.derivation = dd.dependency) AS has_output "
            "FROM derivation_dependency dd "
            "LEFT JOIN derivation d ON d.id = dd.dependency "
            "LEFT JOIN derivation_build b ON b.derivation = dd.dependency "
            "WHERE dd.derivation = ? "
            "  AND (b.status IS NULL OR b.status NOT IN (3, 7) OR NOT b.fetchable)",
            (a["derivation"],),
        ):
            label = dep["name"] or dep["id"]
            if dep["derivation_row"] is None and dep["build_row"] is None:
                out.append(f"    dep {label} not in this report")
            elif dep["derivation_row"] is not None and not dep["inputs_recorded"]:
                twin_with_recorded_inputs_id = _find_twin_with_recorded_inputs(conn, dep["id"])
                out.append(
                    f"    dep {label} has no recorded inputs"
                    + ("" if dep["has_output"] else " (output unknown)")
                    + (
                        f"; twin {twin_with_recorded_inputs_id} has the same output hashes "
                        f"and recorded inputs"
                        if twin_with_recorded_inputs_id
                        else ""
                    )
                )
            elif dep["unrecorded_input_closure_count"]:
                out.append(
                    f"    dep {label} has {dep['unrecorded_input_closure_count']} build inputs "
                    f"without recorded inputs in its closure"
                )
            elif dep["build_row"] is None:
                out.append(f"    dep {label} no build row")
            else:
                fetchable = "fetchable" if dep["fetchable"] else "not fetchable"
                out.append(
                    f"    dep {label} status "
                    f"{BUILD_STATUS.get(dep['status'], dep['status'])} {fetchable}"
                )

    return _lines(out)


def _find_twin_with_recorded_inputs(conn: sqlite3.Connection, derivation: str) -> str | None:
    row = conn.execute(
        "SELECT twin.id FROM derivation_output own "
        "JOIN derivation_output other ON other.hash = own.hash "
        "  AND other.derivation <> own.derivation "
        "JOIN derivation twin ON twin.id = other.derivation "
        "WHERE own.derivation = ? AND twin.inputs_recorded "
        "ORDER BY twin.id LIMIT 1",
        (derivation,),
    ).fetchone()
    return row["id"] if row else None


def failed(conn: sqlite3.Connection, log_for: str | None = None) -> str:
    if log_for:
        if not table_exists(conn, "build_log"):
            return "this report was generated without logs"
        row = conn.execute(
            "SELECT log FROM build_log WHERE build_attempt = ?", (log_for,)
        ).fetchone()
        return row["log"] if row else f"no log for attempt {log_for}"

    rows = conn.execute(
        "SELECT id, outcome, reason, failure_message FROM build_attempt "
        "WHERE outcome IN (3, 4) ORDER BY build_finished_at"
    ).fetchall()
    if not rows:
        return "no failed attempts"

    has_logs = table_exists(conn, "build_log")
    out = []
    for r in rows:
        reason = ATTEMPT_REASON.get(r["reason"], r["reason"])
        out.append(f"{r['id']}  {reason}")
        if r["failure_message"]:
            out.append(f"    {r['failure_message'].splitlines()[0][:160]}")
        if has_logs:
            out.append(f"    log: gradient-report failed --log {r['id']}")
    return _lines(out)


def workers(conn: sqlite3.Connection) -> str:
    if not table_exists(conn, "worker_registration"):
        return "this report was generated without instance context"

    out = ["registrations:"]
    for r in conn.execute(
        "SELECT worker_id, display_name, active, managed, enable_build, created_at "
        "FROM worker_registration"
    ):
        state = "active" if r["active"] else "INACTIVE"
        managed = "managed" if r["managed"] else "self-registered"
        out.append(
            f"  {r['display_name']} ({r['worker_id']}) {state}, {managed}, since {r['created_at']}"
        )

    out += ["", "connections:"]
    connections = 0
    for r in conn.execute(
        "SELECT worker_id, connected_at, disconnected_at, reason FROM worker_connection "
        "ORDER BY connected_at DESC"
    ):
        connections += 1
        if r["disconnected_at"]:
            out.append(
                f"  {r['worker_id']} {r['connected_at']} -> {r['disconnected_at']} reason {r['reason']}"
            )
        else:
            out.append(f"  {r['worker_id']} {r['connected_at']} -> still open")

    # A registered worker that never connected is the whole "workers are not
    # registering" symptom, so say it rather than printing an empty heading.
    if connections == 0:
        out.append("  none: no worker ever connected for this project")

    return _lines(out)


def sql(conn: sqlite3.Connection, query: str) -> str:
    rows = conn.execute(query).fetchall()
    if not rows:
        return "(no rows)"
    header = " | ".join(rows[0].keys())
    body = [" | ".join("" if v is None else str(v) for v in r) for r in rows]
    return _lines([header, "-" * len(header), *body])
