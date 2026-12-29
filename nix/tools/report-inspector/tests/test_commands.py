# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
# SPDX-License-Identifier: AGPL-3.0-only
"""The fixture is built here rather than committed as a binary: a checked-in
.db drifts silently from the schema it is meant to represent, and this way the
expected shape is readable in the diff."""

from __future__ import annotations

import sqlite3

import pytest

from gradient_report import commands
from gradient_report.db import SUPPORTED_SCHEMA, NotAReport, UnsupportedSchema, open_report

EVAL_ID = "01a05a38-3276-7252-bc05-c139d9c8a015"


def build_report(path, *, schema_version: int = SUPPORTED_SCHEMA, with_instance: bool = True) -> None:
    conn = sqlite3.connect(path)
    conn.executescript(
        """
        CREATE TABLE report_meta (schema_version INTEGER, gradient_version TEXT,
            gradient_commit_hash TEXT, generated_at TEXT, evaluation TEXT, anonymize_identities INTEGER,
            anonymize_packages INTEGER, include_logs INTEGER, include_instance INTEGER);
        CREATE TABLE report_manifest ("table" TEXT, rows_included INTEGER,
            rows_available INTEGER, filter TEXT, redactions TEXT);
        CREATE TABLE evaluation (id TEXT, status INTEGER, created_at TEXT,
            fetch_started_at TEXT, eval_flake_started_at TEXT, eval_drv_started_at TEXT,
            building_started_at TEXT, finished_at TEXT);
        CREATE TABLE derivation (id TEXT, name TEXT, inputs_recorded INTEGER,
            unrecorded_input_closure_count INTEGER);
        CREATE TABLE derivation_output (derivation TEXT, hash TEXT);
        CREATE TABLE derivation_input_source (derivation TEXT, hash TEXT);
        CREATE TABLE cached_path (hash TEXT);
        CREATE TABLE derivation_text (hash TEXT);
        CREATE TABLE derivation_build (id TEXT, derivation TEXT, status INTEGER,
            cache_available INTEGER, probed INTEGER, fetchable INTEGER, blocking_deps INTEGER,
            wanted INTEGER, missing_runtime_deps INTEGER);
        CREATE TABLE derivation_dependency (id TEXT, derivation TEXT, dependency TEXT);
        CREATE TABLE build_job (id TEXT, evaluation TEXT, derivation TEXT,
            derivation_build TEXT);
        CREATE TABLE build_attempt (id TEXT, outcome INTEGER, reason INTEGER,
            failure_message TEXT, build_started_at TEXT, build_finished_at TEXT);
        CREATE TABLE dispatched_job (queued_at TEXT, dispatched_at TEXT,
            finished_at TEXT, worker_id TEXT);
        CREATE TABLE phase_event (at TEXT, phase INTEGER, event INTEGER, worker_id TEXT);
        CREATE TABLE build_log (build_attempt TEXT PRIMARY KEY, log TEXT);
        """
    )
    conn.execute(
        "INSERT INTO report_meta VALUES (?, '1.3.0', '9fceb02d0ae598e95dc970b74767f19372d61af8',"
        " '2026-09-01T00:00:00', ?, 1, 0, 1, 1)",
        (schema_version, EVAL_ID),
    )
    # The real case this was built for: Aborted, but never settled.
    conn.execute(
        "INSERT INTO evaluation VALUES (?, 7, '2026-08-31T23:47:07', '2026-08-31T23:47:10',"
        " '2026-08-31T23:48:08', '2026-08-31T23:48:08', NULL, NULL)",
        (EVAL_ID,),
    )
    conn.execute("INSERT INTO derivation VALUES ('d1', 'vendor-registry', 0, 0)")
    conn.execute("INSERT INTO derivation VALUES ('d2', 'cargo-package-clap_complete-4.6.9', 1, 0)")
    conn.execute("INSERT INTO derivation VALUES ('d3', 'nixos-system-builder-1', 1, 0)")
    conn.execute("INSERT INTO derivation VALUES ('d4', 'openssl-3.7.2', 1, 0)")
    conn.execute("INSERT INTO derivation VALUES ('d5', 'zlib-1.3.2', 1, 0)")
    conn.execute("INSERT INTO derivation VALUES ('d6', 'boundary-dep', 1, 0)")
    conn.execute("INSERT INTO derivation VALUES ('d7', 'libidn2-2.3.8', 1, 0)")
    # `inputs_recorded` and `blocking_deps` leave b1 blocked. A count alone can block b3.
    # Separate checks cover each gate, so open gates stay unnamed in the report. The
    # build-from-source path is open at b4. The cache path is open at b5. b7 is a
    # passthrough that nobody needs.
    conn.execute("INSERT INTO derivation_build VALUES ('b1', 'd1', 1, 0, 1, 0, 1, 1, 0)")
    conn.execute("INSERT INTO derivation_build VALUES ('b2', 'd2', 4, 0, 1, 0, 0, 1, 0)")
    conn.execute("INSERT INTO derivation_build VALUES ('b3', 'd3', 1, 0, 1, 0, 2, 1, 0)")
    conn.execute("INSERT INTO derivation_build VALUES ('b4', 'd4', 0, 0, 1, 0, 0, 1, 0)")
    conn.execute("INSERT INTO derivation_build VALUES ('b5', 'd5', 1, 1, 1, 1, 0, 1, 0)")
    # b6 is the dependency boundary: exported so whether b1 can start can be read, but not
    # this evaluation's work, so it has no build_job row.
    conn.execute("INSERT INTO derivation_build VALUES ('b6', 'd6', 0, 0, 1, 0, 0, 0, 0)")
    conn.execute("INSERT INTO derivation_build VALUES ('b7', 'd7', 0, 1, 1, 1, 0, 0, 0)")
    # d10 is wanted with every visible gate open, but the probe has not answered
    # for it: nothing below it is wanted yet, and the columns above cannot say so.
    conn.execute("INSERT INTO derivation VALUES ('d10', 'gzip-1.14', 1, 0)")
    conn.execute("INSERT INTO derivation_build VALUES ('b10', 'd10', 0, 0, 0, 0, 0, 1, 0)")
    # d1 named d8. No recorded inputs and no outputs appear for d8. Recorded inputs exist
    # for d9. The closure can still count two build inputs without them. No recorded
    # inputs exist for d13. The same output hash and recorded inputs belong to its twin d14.
    conn.execute("INSERT INTO derivation VALUES ('d8', 'openssl-3.6.3', 0, 0)")
    conn.execute("INSERT INTO derivation VALUES ('d9', 'curl-8.21.0', 1, 2)")
    conn.execute("INSERT INTO derivation VALUES ('d13', 'libffi-3.5.2', 0, 0)")
    conn.execute("INSERT INTO derivation VALUES ('d14', 'libffi-3.5.2', 1, 0)")
    conn.execute("INSERT INTO derivation_build VALUES ('b8', 'd8', 0, 0, 1, 0, 1, 1, 0)")
    conn.execute("INSERT INTO derivation_build VALUES ('b9', 'd9', 0, 0, 1, 0, 1, 1, 0)")
    conn.execute("INSERT INTO derivation_build VALUES ('b13', 'd13', 0, 0, 1, 0, 0, 1, 0)")
    # d11 has `cache_available`, but no output row. Only the build path from source
    # applies. Its `.drv` file and input sources are absent from the cache. A later
    # evaluation withdrew the probe answer for d12.
    conn.execute("INSERT INTO derivation VALUES ('d11', 'bash-5.3', 1, 0)")
    conn.execute("INSERT INTO derivation VALUES ('d12', 'xz-5.8.1', 1, 0)")
    conn.execute("INSERT INTO derivation_build VALUES ('b11', 'd11', 0, 1, 1, 0, 0, 1, 0)")
    conn.execute("INSERT INTO derivation_build VALUES ('b12', 'd12', 0, 0, 1, 0, 0, 1, 0)")
    conn.execute("INSERT INTO derivation_input_source VALUES ('d11', 'src-bash-patch')")
    conn.executemany(
        "INSERT INTO derivation_output VALUES (?, ?)",
        [("d5", "out-zlib"), ("d13", "out-libffi"), ("d14", "out-libffi")],
    )
    conn.executescript(
        """
        ALTER TABLE derivation ADD COLUMN hash TEXT;
        UPDATE derivation SET hash = 'drv-' || id;
        INSERT INTO cached_path SELECT hash FROM derivation WHERE id NOT IN ('d4', 'd11');
        INSERT INTO derivation_text SELECT hash FROM derivation WHERE id = 'd4';
        INSERT INTO derivation_input_source SELECT 'd4', hash FROM derivation WHERE id = 'd4';
        ALTER TABLE derivation_build ADD COLUMN probed_at TEXT;
        UPDATE derivation_build SET probed_at = '2026-08-31T23:48:00'
            WHERE probed AND id <> 'b12';
        """
    )
    for build, drv in (("b1", "d1"), ("b2", "d2"), ("b3", "d3"), ("b4", "d4"),
                        ("b5", "d5"), ("b7", "d7"), ("b10", "d10"), ("b11", "d11"),
                        ("b12", "d12")):
        conn.execute(
            "INSERT INTO build_job VALUES (?, ?, ?, ?)", (f"j-{build}", EVAL_ID, drv, build)
        )
    conn.execute("INSERT INTO derivation_dependency VALUES ('dd1', 'd1', 'd2')")
    conn.execute("INSERT INTO derivation_dependency VALUES ('dd2', 'd3', 'd1')")
    conn.execute("INSERT INTO derivation_dependency VALUES ('dd3', 'd3', 'd2')")
    conn.execute("INSERT INTO derivation_dependency VALUES ('dd4', 'd1', 'd6')")
    conn.execute("INSERT INTO derivation_dependency VALUES ('dd6', 'd1', 'd8')")
    conn.execute("INSERT INTO derivation_dependency VALUES ('dd7', 'd1', 'd9')")
    conn.execute("INSERT INTO derivation_dependency VALUES ('dd8', 'd1', 'd13')")
    # An edge whose far end the file does not carry. A closed export has none;
    # an older report is full of them and must not read as a clean graph.
    conn.execute("INSERT INTO derivation_dependency VALUES ('dd5', 'd3', 'd-elsewhere')")
    conn.execute(
        "INSERT INTO build_attempt VALUES ('a1', 3, 8, 'input prefetch failed', "
        "'2026-08-31T23:47:30', '2026-08-31T23:47:50')"
    )
    conn.execute("INSERT INTO build_log VALUES ('a1', 'error: NAR size mismatch')")
    conn.execute(
        "INSERT INTO report_manifest VALUES ('build_log', 1, 8805, 'failed attempts only', 'none')"
    )

    if with_instance:
        conn.executescript(
            """
            CREATE TABLE worker_registration (worker_id TEXT, display_name TEXT,
                active INTEGER, managed INTEGER, enable_build INTEGER, created_at TEXT);
            CREATE TABLE worker_connection (worker_id TEXT, connected_at TEXT,
                disconnected_at TEXT, reason INTEGER);
            CREATE TABLE config_snapshot (key TEXT, value TEXT);
            CREATE TABLE message_timing (metric TEXT, message_kind TEXT, minute TEXT,
                count INTEGER, sum REAL, min REAL, max REAL);
            """
        )
        conn.executemany(
            "INSERT INTO message_timing VALUES (?, ?, ?, ?, ?, ?, ?)",
            [
                ("graph.transaction_ms", "BuildOutput", "2026-12-10 10:00:00", 4, 200.0, 10.0, 90.0),
                ("scheduler.message_ms", "Release", "2026-12-10 10:00:00", 10, 30.0, 1.0, 9.0),
                ("scheduler.abandoned_dispatch_claims", "error", "2026-12-10 10:00:00", 3, 3.0, 1.0, 1.0),
            ],
        )
        conn.execute(
            "INSERT INTO worker_registration VALUES ('w1', 'builder-1', 0, 0, 1, '2026-08-01')"
        )
        conn.execute("INSERT INTO config_snapshot VALUES ('inputs_unavailable_max_loops', '3')")

    conn.commit()
    conn.close()


@pytest.fixture
def report(tmp_path):
    path = tmp_path / "r.db"
    build_report(path)
    return open_report(path)


def test_refuses_a_report_newer_than_the_schema_it_reads(tmp_path):
    path = tmp_path / "future.db"
    build_report(path, schema_version=999)
    with pytest.raises(UnsupportedSchema, match="newer"):
        open_report(path)


# Deleted columns are as fatal as added columns. Schema 24 doesn't have
# `derivation.inputs_recorded`, so opening the report can only postpone the crash to the
# command.
def test_refuses_a_report_older_than_the_schema_it_reads(tmp_path):
    path = tmp_path / "past.db"
    build_report(path, schema_version=SUPPORTED_SCHEMA - 1)
    with pytest.raises(UnsupportedSchema, match="older"):
        open_report(path)


# The schema moved 12 -> 16 inside release 1.3.0, so a refusal that sends the
# reader to "the report's own version" names a build they already have.
def test_refusal_names_both_schemas_and_how_to_build_the_right_inspector(tmp_path):
    path = tmp_path / "future.db"
    build_report(path, schema_version=SUPPORTED_SCHEMA + 4)
    with pytest.raises(UnsupportedSchema) as raised:
        open_report(path)
    message = str(raised.value)
    assert str(SUPPORTED_SCHEMA + 4) in message
    assert str(SUPPORTED_SCHEMA) in message
    assert "nix build .#gradient-report" in message
    assert "version" not in message.replace("gradient-report", "")


def test_rejects_a_file_that_is_not_a_report(tmp_path):
    path = tmp_path / "random.db"
    sqlite3.connect(path).execute("CREATE TABLE t (x INTEGER)")
    with pytest.raises(NotAReport):
        open_report(path)


def test_summary_flags_a_terminal_status_that_never_settled(report):
    out = commands.summary(report)
    assert "Aborted" in out
    assert "terminal status with no finished_at" in out


def test_summary_names_the_commit_that_wrote_the_report(report):
    assert "Gradient 1.3.0 (commit 9fceb02d0ae598e95dc970b74767f19372d61af8)" in commands.summary(report)


def test_summary_counts_builds_and_failure_reasons(report):
    out = commands.summary(report)
    assert "FailedPermanent" in out
    assert "InputsUnavailable" in out


def test_summary_shows_server_time_and_abandoned_claims(report):
    out = commands.summary(report)
    assert "graph writer time by message kind:" in out
    assert "  BuildOutput        n=4 total=200ms mean=50.0ms max=90ms" in out
    assert "scheduler time by message kind:" in out
    assert "  Release            n=10 total=30ms mean=3.0ms max=9ms" in out
    assert "abandoned claims: 3" in out


def test_summary_shows_how_long_a_build_started_after_its_input_was_committed(tmp_path):
    path = tmp_path / "waiting.db"
    build_report(path, with_instance=False)
    conn = sqlite3.connect(path)
    conn.execute(
        "CREATE TABLE dispatched_job_phase (dispatched_job TEXT, phase INTEGER, "
        "start_ms INTEGER, end_ms INTEGER)"
    )
    conn.executemany(
        "INSERT INTO dispatched_job_phase VALUES (?, ?, ?, ?)",
        [("j1", 19, 0, 40), ("j1", 10, 45, 900), ("j2", 19, 0, 10), ("j2", 10, 40, 500),
         ("j3", 10, 0, 100)],
    )
    conn.commit()
    conn.close()
    out = commands.summary(open_report(path))
    assert "input committed -> dependent's build started:" in out
    assert "  n=2 mean=17.5ms max=30ms" in out


def test_summary_without_the_waiting_phase_prints_no_commit_gap(report):
    assert "input committed ->" not in commands.summary(report)


def test_summary_without_message_timing_table_prints_no_timing(tmp_path):
    path = tmp_path / "eval-only.db"
    build_report(path, with_instance=False)
    out = commands.summary(open_report(path))
    assert "graph writer time by message kind:" not in out
    assert "scheduler time by message kind:" not in out
    assert "abandoned claims:" not in out


def test_summary_of_a_member_report_does_not_claim_zero_abandoned_claims(tmp_path):
    path = tmp_path / "member.db"
    build_report(path, with_instance=True)
    conn = sqlite3.connect(path)
    conn.execute("DELETE FROM message_timing")
    conn.commit()
    conn.close()
    assert "abandoned claims:" not in commands.summary(open_report(path))


def test_manifest_shows_what_was_filtered_out(tmp_path):
    path = tmp_path / "filtered.db"
    build_report(path, with_instance=False)
    conn = sqlite3.connect(path)
    conn.execute(
        "INSERT INTO report_manifest VALUES "
        "('dispatched_job', 4, 4, 'without candidates', 'none')"
    )
    conn.commit()
    conn.close()
    out = commands.manifest(open_report(path))
    assert "1 of 8805" in out
    assert "failed attempts only" in out
    assert "4 of 4  (without candidates)" in out


def test_why_stuck_names_the_gate_and_the_blocking_dependency(report):
    lines = commands.why_stuck(report).splitlines()
    stuck = next(line for line in lines if line.startswith("vendor-registry"))
    counted = next(line for line in lines if line.startswith("nixos-system-builder-1"))

    assert "inputs_recorded" in stuck
    assert "blocking_deps = 1" in stuck
    # `fetchable` says whether this build can serve the builds that WANT it, so it is
    # never a gate on the build itself and `inputs_recorded` is open on b3.
    assert "fetchable" not in stuck
    assert "blocking_deps = 2" in counted
    assert "inputs_recorded" not in counted

    assert "    dep cargo-package-clap_complete-4.6.9 status FailedPermanent not fetchable" in lines


def test_why_stuck_opens_a_build_on_either_path(report):
    lines = commands.why_stuck(report).splitlines()
    from_source = next(line for line in lines if line.startswith("openssl-3.7.2"))
    from_cache = next(line for line in lines if line.startswith("zlib-1.3.2"))

    assert from_source.endswith("every gate open")
    assert from_cache.endswith("every gate open")


def test_why_stuck_names_a_missing_drv_file_and_input_source_without_an_output_row(report):
    lines = commands.why_stuck(report).splitlines()
    no_output = next(line for line in lines if line.startswith("bash-5.3"))

    assert ".drv file not in the cache" in no_output
    assert "1 input sources not in the cache" in no_output
    assert "every gate open" not in no_output


def test_why_stuck_names_a_withdrawn_probe_answer(report):
    lines = commands.why_stuck(report).splitlines()
    withdrawn = next(line for line in lines if line.startswith("xz-5.8.1"))

    assert "probed_at: a later evaluation withdrew the probe answer" in withdrawn


def test_why_stuck_names_the_wanted_gate(report):
    """An unwanted passthrough passes every other gate and is never promoted. The
    export used to omit `wanted` entirely, so the inspector called that build
    fully open and the operator went looking in the wrong place."""
    lines = commands.why_stuck(report).splitlines()
    unwanted = next(line for line in lines if line.startswith("libidn2-2.3.8"))

    assert "wanted" in unwanted
    assert "every gate open" not in unwanted


def test_why_stuck_names_a_build_the_probe_has_not_answered(report):
    """Wanting stops at an unprobed build, so its inputs read as unwanted with
    no reason of their own. The probe's answer is the reason, and it is the one
    the other gate columns cannot carry."""
    lines = commands.why_stuck(report).splitlines()
    unprobed = next(line for line in lines if line.startswith("gzip-1.14"))

    assert "probed" in unprobed
    assert "every gate open" not in unprobed


def test_why_stuck_reports_only_the_builds_this_evaluation_drove(report):
    """The dependency boundary is in the file so the start check can be read off it,
    not because the evaluation is waiting on it as work of its own."""
    lines = commands.why_stuck(report).splitlines()

    assert not any(line.startswith("boundary-dep") for line in lines)
    assert "    dep boundary-dep status Created not fetchable" in lines


def test_why_stuck_names_a_dependency_without_recorded_inputs(report):
    lines = commands.why_stuck(report).splitlines()

    assert "    dep openssl-3.6.3 has no recorded inputs (output unknown)" in lines


def test_why_stuck_points_at_a_twin_with_recorded_inputs(report):
    lines = commands.why_stuck(report).splitlines()

    assert (
        "    dep libffi-3.5.2 has no recorded inputs; "
        "twin d14 has the same output hashes and recorded inputs"
    ) in lines


def test_why_stuck_names_an_incomplete_subtree(report):
    lines = commands.why_stuck(report).splitlines()

    assert "    dep curl-8.21.0 has 2 build inputs without recorded inputs in its closure" in lines


def test_why_stuck_says_when_a_dependency_is_not_in_the_report(report):
    """A dependency the export left out used to be dropped by an inner join, so
    the build named a count it then listed nothing for. Whatever the scope, the
    edge is evidence and has to be printed as what it is."""
    lines = commands.why_stuck(report).splitlines()

    assert "    dep d-elsewhere not in this report" in lines


def test_failed_lists_attempts_and_dumps_one_log(report):
    listing = commands.failed(report)
    assert "InputsUnavailable" in listing
    assert "input prefetch failed" in listing
    assert commands.failed(report, "a1") == "error: NAR size mismatch"
    assert "no log" in commands.failed(report, "nope")


def test_workers_says_so_when_none_ever_connected(report):
    out = commands.workers(report)
    assert "INACTIVE" in out
    assert "no worker ever connected" in out


def test_commands_degrade_when_a_section_was_not_included(tmp_path):
    path = tmp_path / "eval-only.db"
    build_report(path, with_instance=False)
    conn = open_report(path)
    assert "without instance context" in commands.workers(conn)


def test_sql_is_raw_access(report):
    out = commands.sql(report, "SELECT name FROM derivation ORDER BY name")
    assert "vendor-registry" in out
    assert commands.sql(report, "SELECT 1 WHERE 0") == "(no rows)"
