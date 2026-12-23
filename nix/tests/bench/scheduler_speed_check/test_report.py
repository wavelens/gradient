# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import contextlib
import io
import json
import pathlib
import tempfile
import unittest

import compare_speed_runs
import write_report
import page
from report import (compute_speed_report, divide_counts_by_builds, format_speed_summary, phase_ms_per_completed_build,
                    speed_check_failures)

COUNTS = {"transactions": 40_000, "statements": 100_000}
LIMITS = pathlib.Path(__file__).resolve().parent / "scheduler_scaling_limits.json"


def metric(total, max_value=None):
    return {"sample_count": 1, "sample_sum": total, "max_value": total if max_value is None else max_value}


def phase(completed, builds_per_second=120.0, writer_ms_per_build=8.0):
    return {"phase_wall_time_ms": 1000, "completed_builds": completed, "builds_per_second": builds_per_second,
            "writer_transaction_ms_by_message_kind": {"build_output": metric(writer_ms_per_build * completed)},
            "scheduler_message_ms": {"EnqueueMany": metric(2.0 * completed)},
            "pass_ms_by_part": {"kick": metric(2.0 * completed), "timer": metric(100.0)},
            "dispatch_milliseconds_by_step": {"claim": metric(20.0 * completed)},
            "queued_builds": completed, "statement_execution_ms": 5.0 * completed,
            "sql_statement_count": 10 * completed, "committed_transactions": 3 * completed}


def measurements(wall_ms=1000, builds=20_000):
    statement = {"query": "SELECT 1", "calls": 5, "total_ms": 1.5, "row_count": 5, "shared_buffer_hits": 50}
    return {"derivations": builds, "builds": builds, "workers": 16, "slots_per_worker": 128,
            "cargo_profile": "test",
            "wall_ms": wall_ms,
            "simulated_build_duration_ms": 100,
            "analyze_count": 2,
            "phases_ms": {"eval_reported": 10, "first_assignment": 50, "first_wide_assignment": 400,
                          "last_completion": 900, "evaluation_finished": 1000},
            "optimal_wall_ms": {"chain": 200, "wide": 100},
            "graph_measurement": {"strict_chain_derivations": 2, "wide_phase_derivation_count": builds - 2,
                                  "wide_dependency_levels": 1,
                                  "closure_size_summary": {"min": 200, "median": 1400, "max": 5400}},
            "steady_builds_per_second": 12.5,
            "counts": COUNTS,
            "top_statements": {"by_total_time": [statement], "by_calls": [dict(statement, query="SELECT 2")]},
            "all_statements": [statement, dict(statement, query="SELECT 2")],
            "phase_measurements": {"startup": phase(0, builds_per_second=0.0), "chain": phase(2),
                                   "wide": phase(builds - 2)},
            "latency_percentiles": {"chain_build_interval_ms": {"median": 110.0, "percentile_95": 150.0,
                                                                "max_value": 200.0},
                                    "chain_hop_percentiles_before_record_end": {"median": 110.0,
                                                                                "percentile_95": 150.0,
                                                                                "max_value": 200.0}},
            "transaction_measurements": {"writer_ms": builds * 1.0, "record_transaction_count": 1,
                                         "max_transaction_ms": 300.0, "last_record_finished_ms": 400},
            "max_builds_in_progress": 2048,
            "cache_queries": {"direct_inputs": cache_query_summary(builds, 5 * builds, 5 * builds),
                              "input_closure": cache_query_summary(builds // 16, 900 * (builds // 16),
                                                                    900 * (builds // 16))},
            "max_cache_queries_in_flight": 640,
            "heap_memory": {"heap_bytes_before_run": 512 * 1048576,
                                "peak_server_heap_bytes": 512 * 1048576 + 2048 * builds,
                                "heap_bytes_per_derivation": 2048},
            "upstream_cache": {"request_count": 900, "two_second_delay_count": 9}}


def cache_query_summary(queries, paths, found, failed=0, answered=None):
    return {"queries": queries, "paths": paths, "answered_paths": paths if answered is None else answered,
            "found_paths": found, "failed_queries": failed,
            "latency_ms": {"median": 4.0, "percentile_95": 12.5, "max_value": 80.0}}


def busy_workers_dispatch():
    return {"derivations": 12_561, "workers": 64, "slots_per_worker": 4, "cpu_percent_per_build": 50.0,
            "cargo_profile": "test", "simulated_build_duration_ms": 100, "excess_ready_builds": 12_304,
            "slot_freed_to_assigned_ms": {"median": 3.5, "percentile_95": 21.25, "max_value": 140.0},
            "slot_freed_to_assigned_count": 12_100,
            "ready_to_dispatched_percentiles_ms": {"median": 1800.0, "percentile_95": 4200.0, "max_value": 4900.0},
            "wide_phase_wall_ms": 30_000, "optimal_wide_phase_wall_ms": 4_900,
            "steady_builds_per_second": 410.5, "optimal_builds_per_second": 2560.0,
            "max_builds_in_progress": 256,
            "dispatch_milliseconds_by_step": {"claim write": metric(600.0, max_value=9.5)},
            "scheduler_message_ms": {"AssignPendingJobs": metric(750.0), "EnqueueMany": metric(250.0)},
            "step_duration_percentiles": {"upload": {"median": 39.1, "percentile_95": 100.2, "max_value": 236.0}}}


def write_report_files(tmp, busy=None):
    folder = pathlib.Path(tmp)
    (folder / "measurements.json").write_text(json.dumps(measurements()))
    (folder / "baseline.json").write_text(json.dumps(baseline()))
    if busy is not None:
        (folder / "busy_workers_dispatch.json").write_text(json.dumps(busy))
    with contextlib.redirect_stdout(io.StringIO()):
        code = write_report.main([str(folder / "measurements.json"), str(folder / "baseline.json"), tmp])
    return code, (folder / "summary.txt").read_text(), (folder / "report" / "index.html").read_text()


def passing_run(builds):
    run = measurements(wall_ms=100_000, builds=builds)
    run["phases_ms"].update(first_assignment=1_000, first_wide_assignment=21_000)
    run["optimal_wall_ms"]["chain"] = 20_000
    return run


def with_statement(run, query, calls, shared_buffer_hits, total_ms=100.0, row_count=None):
    statement = {"query": query, "calls": calls, "total_ms": total_ms,
                 "row_count": calls if row_count is None else row_count,
                 "shared_buffer_hits": shared_buffer_hits}
    run["all_statements"].append(statement)
    return run


def compare(small, large):
    with tempfile.TemporaryDirectory() as tmp:
        paths = [pathlib.Path(tmp) / name for name in ("small.json", "large.json")]
        for path, run in zip(paths, (small, large)):
            path.write_text(json.dumps(run))
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = compare_speed_runs.main([str(paths[0]), str(paths[1]), str(LIMITS)])
    return code, out.getvalue().splitlines()


def chain_then_wide_run():
    run = measurements(wall_ms=50_000, builds=2_000)
    run["phases_ms"].update(first_assignment=15_000, first_wide_assignment=40_000, evaluation_finished=50_000)
    run["optimal_wall_ms"] = {"chain": 20_000, "wide": 2_000}
    run["graph_measurement"].update(strict_chain_derivations=200, wide_phase_derivation_count=1_800,
                                    wide_dependency_levels=20)
    return run


def baseline(limits=None, reference=None):
    return {"reference_wall_ms": reference,
            "limits_per_build": {"transactions": 2, "statements": 5} if limits is None else limits,
            "spread_per_build": {"transactions": [1.8, 2.1]}}


class ReportTest(unittest.TestCase):
    def test_a_count_over_its_limit_fails(self):
        failures = speed_check_failures(measurements(), baseline({"transactions": 1.9, "statements": 5}))
        self.assertEqual(len(failures), 1)
        self.assertIn("transactions", failures[0])

    def test_every_limit_is_near_the_largest_measured_count(self):
        shipped = json.loads((pathlib.Path(__file__).resolve().parent / "baseline.json").read_text())
        self.assertEqual(shipped["limits_per_build"].keys(), shipped["spread_per_build"].keys())
        for name, limit in shipped["limits_per_build"].items():
            largest = shipped["spread_per_build"][name][1]
            self.assertLessEqual(limit, max(0.1, 1.5 * largest), name)

    def test_a_count_at_its_limit_passes(self):
        self.assertEqual(speed_check_failures(measurements(), baseline()), [])

    def test_per_build_values_divide_totals_by_builds(self):
        self.assertEqual(divide_counts_by_builds(measurements())["transactions"], 2.0)

    def test_wall_time_over_three_times_the_reference_fails(self):
        self.assertEqual(speed_check_failures(measurements(wall_ms=30_000), baseline(reference=10_000)), [])
        self.assertEqual(len(speed_check_failures(measurements(wall_ms=30_001), baseline(reference=10_000))), 1)

    def test_no_reference_skips_the_wall_verdict(self):
        slow = measurements(wall_ms=10**9)
        self.assertEqual(speed_check_failures(slow, baseline()), [])
        self.assertIn("reference missing", format_speed_summary(slow, baseline(), []))

    def test_a_count_without_a_limit_fails(self):
        self.assertIn("statements", speed_check_failures(measurements(), baseline({"transactions": 2}))[0])
        extra = baseline({"transactions": 2, "statements": 5, "frames": 1})
        self.assertIn("frames", speed_check_failures(measurements(), extra)[0])

    def test_missing_measurements_exit_non_zero(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = pathlib.Path(tmp) / "absent.json"
            base = pathlib.Path(tmp) / "baseline.json"
            base.write_text(json.dumps(baseline()))
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                self.assertEqual(write_report.main([str(path), str(base), tmp]), 1)
            self.assertIn(str(path), err.getvalue())

    def test_distance_from_optimal_splits_the_run_at_the_first_wide_assignment(self):
        distance = compute_speed_report(chain_then_wide_run())
        self.assertEqual(distance["startup"], {"first_build_assignment_wall_ms": 15_000})
        self.assertEqual(distance["chain"], {"phase_wall_time_ms": 25_000, "optimal_wall_ms": 20_000,
                                             "efficiency_percent": 80.0, "server_overhead_per_hop_ms": 25.0})
        self.assertEqual(distance["wide"], {"phase_wall_time_ms": 10_000, "optimal_wall_ms": 2_000,
                                            "efficiency_percent": 20.0, "builds_per_second": 180.0,
                                            "wide_phase_max_builds_per_second": 900.0})
        self.assertEqual(distance["total"], {"phase_wall_time_ms": 50_000, "optimal_wall_ms": 22_000,
                                             "efficiency_percent": 44.0})

    def test_summary_and_page_show_the_distance_from_optimal(self):
        run = chain_then_wide_run()
        summary = format_speed_summary(run, baseline(), [])
        self.assertIn("startup 15000 ms before the first build assignment", summary)
        self.assertIn("chain phase 25000 ms, optimal 20000 ms, efficiency 80.0%, 25.0 ms overhead per hop", summary)
        self.assertIn("wide phase 10000 ms, optimal 2000 ms, efficiency 20.0%, 180.0 of 900.0 builds/s", summary)
        self.assertIn("total 50000 ms, optimal 22000 ms, efficiency 44.0%", summary)
        html = page.render_speed_check_page(run, baseline(), [])
        for expected in ["Distance from optimal", "first wide-phase assignment", "80.0%", "25.0", "180.0",
                         "900.0", "44.0%", "1400", "15000 ms before the first build assignment"]:
            self.assertIn(expected, html)

    def test_summary_json_holds_the_distance_from_optimal(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = pathlib.Path(tmp) / "measurements.json"
            base = pathlib.Path(tmp) / "baseline.json"
            path.write_text(json.dumps(chain_then_wide_run()))
            base.write_text(json.dumps(baseline()))
            with contextlib.redirect_stdout(io.StringIO()):
                write_report.main([str(path), str(base), tmp])
            summary = json.loads((pathlib.Path(tmp) / "summary.json").read_text())
            self.assertEqual(summary["distance_from_optimal"]["total"]["efficiency_percent"], 44.0)

    def test_page_shows_value_baseline_and_change(self):
        html = page.render_speed_check_page(measurements(), baseline({"transactions": 1.6, "statements": 5}), [])
        for expected in ["2.00", "1.6", "+25.0%", "1.8 to 2.1", "evaluation_finished", "SELECT 1", "SELECT 2",
                         "Top statements by total time", "Top statements by calls"]:
            self.assertIn(expected, html)

    def test_summary_shows_the_per_build_times_of_each_phase(self):
        summary = format_speed_summary(measurements(), baseline(), [])
        self.assertRegex(summary, r"wide +1000 +19998 +120\.0 +8\.00 +2\.00 +2\.00 +20\.00 +5\.00")
        self.assertRegex(summary, r"startup +1000 +0 +0\.0 +- +- +- +- +-")
        self.assertIn("admission ms per admitted build", summary)

    def test_an_answered_query_missing_a_path_fails(self):
        run = measurements()
        run["cache_queries"]["direct_inputs"] = cache_query_summary(10, 50, 39, failed=2, answered=40)
        failures = speed_check_failures(run, baseline())
        self.assertEqual(len(failures), 1)
        self.assertIn("39 of 40 paths", failures[0])

    def test_failed_queries_alone_do_not_fail(self):
        run = measurements()
        run["cache_queries"]["direct_inputs"] = cache_query_summary(10, 50, 40, failed=2, answered=40)
        self.assertEqual(speed_check_failures(run, baseline()), [])

    def test_a_run_without_cache_queries_still_reports(self):
        run = measurements()
        del run["cache_queries"], run["max_cache_queries_in_flight"]
        self.assertEqual(speed_check_failures(run, baseline()), [])
        self.assertNotIn("Cache queries during the run", page.render_speed_check_page(run, baseline(), []))

    def test_summary_and_page_show_cache_query_latency(self):
        run = measurements()
        summary = format_speed_summary(run, baseline(), [])
        self.assertIn("cache queries direct_inputs: 20000 queries, 100000 paths, 100000 found, 0 failed, "
                      "p50 4.0 ms, p95 12.5 ms, max 80.0 ms", summary)
        self.assertIn("cache queries in flight at most: 640", summary)
        html = page.render_speed_check_page(run, baseline(), [])
        for expected in ["Cache queries during the run", "input_closure", "900.0", "12.5", "At most 640"]:
            self.assertIn(expected, html)

    def test_page_lists_the_slowest_timer_step_first(self):
        run = measurements()
        parts = run["phase_measurements"]["wide"]["pass_ms_by_part"]
        parts["timer.admit"] = metric(30.0, max_value=20.0)
        parts["timer.rerank"] = metric(90.0, max_value=70.0)
        html = page.render_speed_check_page(run, baseline(), [])
        self.assertIn("Timer pass steps", html)
        self.assertLess(html.index("timer.rerank"), html.index("timer.admit"))

    def test_summary_and_page_show_server_heap_per_derivation(self):
        run = measurements()
        self.assertIn("peak of the server heap 551 MiB, 2048 bytes per derivation from the start of the run",
                      format_speed_summary(run, baseline(), []))
        self.assertIn("2048 bytes per", page.render_speed_check_page(run, baseline(), []))

    def test_summary_and_page_show_upstream_cache_requests(self):
        run = measurements()
        self.assertIn("upstream cache 900 requests, 9 waited 2 s", format_speed_summary(run, baseline(), []))
        self.assertIn("handled 900 requests", page.render_speed_check_page(run, baseline(), []))

    def test_summary_and_page_show_dispatch_to_busy_workers(self):
        with tempfile.TemporaryDirectory() as tmp:
            code, summary, html = write_report_files(tmp, busy_workers_dispatch())
        self.assertEqual(code, 0)
        self.assertIn("dispatch to busy workers: 64x4 slots at 50% CPU per build, 12304 ready builds beyond all slots, "
                      "slot freed to assigned p50 3.5 p95 21.2 max 140.0 ms (12100 slots), "
                      "ready to dispatched p50 1800.0 p95 4200.0 max 4900.0 ms, 410.5 of 2560.0 builds/s, "
                      "wide phase 30000 ms, optimal 4900 ms", summary)
        for expected in ["Dispatch to Busy Workers", "64 x 4", "50%", "12304", "3.5 / 21.2 / 140.0 (12100 slots)",
                         "1800.0 / 4200.0 / 4900.0", "410.5 of 2560.0", "30000 of 4900", "256 of 256",
                         "claim write", "9.5", "1000.0", "upload", "39.1 / 100.2 / 236.0"]:
            self.assertIn(expected, html)

    def test_a_report_without_the_busy_workers_file_leaves_out_the_section(self):
        with tempfile.TemporaryDirectory() as tmp:
            code, summary, html = write_report_files(tmp)
        self.assertEqual(code, 0)
        self.assertNotIn("dispatch to busy workers", summary)
        self.assertNotIn("Dispatch to Busy Workers", html)


class CompareSpeedRunsTest(unittest.TestCase):
    def test_compare_flags_a_statement_whose_buffers_per_call_grow_tenfold(self):
        small = with_statement(passing_run(2_000), "q", calls=10, shared_buffer_hits=1000)
        large = with_statement(passing_run(20_000), "q", calls=10, shared_buffer_hits=10000)
        code, lines = compare(small, large)
        self.assertEqual(code, 1)
        self.assertIn("2000-20000 c4 FAIL 10.00 2 q", lines)
        self.assertIn("2000-20000 c4 10.00 per call q", lines)

    def test_compare_passes_flat_writer_time(self):
        code, lines = compare(passing_run(2_000), passing_run(20_000))
        self.assertEqual(code, 0, lines)
        self.assertTrue(any(line.startswith("2000-20000 c1 PASS 1.00 1.25 graph writer") for line in lines), lines)

    def test_compare_fails_more_than_three_kilobytes_of_memory_per_derivation(self):
        large = passing_run(20_000)
        large["heap_memory"]["heap_bytes_per_derivation"] = 3073
        code, lines = compare(passing_run(2_000), large)
        self.assertEqual(code, 1)
        self.assertIn("2000-20000 g FAIL 3073 3072 server heap bytes per derivation", lines)
        del large["heap_memory"]
        _, lines = compare(passing_run(2_000), large)
        self.assertIn("2000-20000 g FAIL none 3072 server heap bytes per derivation", lines)

    def test_compare_fails_below_one_hundred_builds_per_second(self):
        large = passing_run(20_000)
        large["phase_measurements"]["wide"]["builds_per_second"] = 28.9
        code, lines = compare(passing_run(2_000), large)
        self.assertEqual(code, 1)
        self.assertTrue(any(line.startswith("2000-20000 b1 FAIL 28.9 100") for line in lines), lines)

    def test_compare_prints_every_exit_target(self):
        _, lines = compare(passing_run(2_000), passing_run(20_000))
        self.assertTrue(all(line.startswith("2000-20000 ") for line in lines), lines)
        self.assertEqual(sorted({line.split()[1] for line in lines}),
                         ["a", "b1", "b2", "c1", "c2", "c3", "c4", "d1", "e1", "e2", "f", "g"])

    def test_per_build_values_divide_phase_sums(self):
        wide = phase(100, writer_ms_per_build=8.0)
        wide["queued_builds"] = 50
        per_build = phase_ms_per_completed_build(wide)
        self.assertEqual(per_build["graph_writer_transaction_ms_per_completed_build"], 8.0)
        self.assertEqual(per_build["admission_ms_per_queued_build"], 4.0)
        self.assertEqual(per_build["dispatch_session_ms"], 20.0)

    def test_timer_p95_falls_back_to_max_without_percentiles(self):
        large = passing_run(20_000)
        large["phase_measurements"]["chain"]["pass_ms_by_part"]["timer"] = metric(400.0, max_value=300.0)
        _, lines = compare(passing_run(2_000), large)
        self.assertTrue(any(line.startswith("2000-20000 d1 FAIL 300.0 250 timer pass p95") for line in lines), lines)
        large["phase_measurements"]["chain"]["pass_ms_by_part"]["timer"]["percentile_95"] = 120.0
        _, lines = compare(passing_run(2_000), large)
        self.assertTrue(any(line.startswith("2000-20000 d1 PASS 120.0 250 timer pass p95") for line in lines), lines)

    def test_compare_fails_a_timer_pass_p95_that_more_than_doubles(self):
        large = passing_run(20_000)
        large["phase_measurements"]["wide"]["pass_ms_by_part"]["timer"] = metric(240.0)
        code, lines = compare(passing_run(2_000), large)
        self.assertEqual(code, 1)
        self.assertTrue(any(line.startswith("2000-20000 d1 PASS 240.0 250") for line in lines), lines)
        self.assertTrue(any(line.startswith("2000-20000 d1 FAIL 2.40 2 timer pass p95 ratio") for line in lines), lines)

    def test_compare_skips_the_ci_wall_target_outside_the_test_profile(self):
        small, large = passing_run(2_000), passing_run(20_000)
        for run in (small, large):
            run["cargo_profile"] = "speed-run-test"
        large["wall_ms"] = 10**9
        code, lines = compare(small, large)
        self.assertEqual(code, 0, lines)
        self.assertIn("2000-20000 a SKIP (profile speed-run-test)", lines)

    def test_compare_fails_a_wide_phase_without_builds(self):
        large = passing_run(20_000)
        large["phase_measurements"]["wide"].update(completed_builds=0, queued_builds=0)
        code, lines = compare(passing_run(2_000), large)
        self.assertEqual(code, 1)
        for prefix in ["2000-20000 b2 FAIL none 10 ", "2000-20000 b2 FAIL none 5 admission",
                       "2000-20000 c1 FAIL none 1.25", "2000-20000 c3 FAIL none 60"]:
            self.assertTrue(any(line.startswith(prefix) for line in lines), (prefix, lines))

    def test_compare_ignores_a_statement_under_one_percent_of_statement_time(self):
        small = with_statement(passing_run(2_000), "q", calls=10, shared_buffer_hits=1000, total_ms=0.01)
        large = with_statement(passing_run(20_000), "q", calls=10, shared_buffer_hits=10000, total_ms=0.01)
        code, lines = compare(small, large)
        self.assertEqual(code, 0, lines)
        self.assertFalse(any(line.endswith(" q") for line in lines), lines)

    def test_compare_fails_a_new_statement_with_many_buffer_hits_per_call(self):
        large = with_statement(passing_run(20_000), "q", calls=10, shared_buffer_hits=20_000)
        code, lines = compare(passing_run(2_000), large)
        self.assertEqual(code, 1)
        self.assertIn("2000-20000 c4 FAIL new 2 q", lines)

    def test_compare_skips_a_new_statement_with_few_buffer_hits_per_call(self):
        large = with_statement(passing_run(20_000), "q", calls=10, shared_buffer_hits=5_000)
        code, lines = compare(passing_run(2_000), large)
        self.assertEqual(code, 0, lines)
        self.assertFalse(any(line.endswith(" q") for line in lines), lines)

    def test_c4_is_judged_per_returned_row(self):
        small = with_statement(passing_run(2_000), "q_linear", calls=10, shared_buffer_hits=1_000, row_count=10)
        large = with_statement(passing_run(20_000), "q_linear", calls=10, shared_buffer_hits=10_000, row_count=100)
        with_statement(small, "DO $$ BEGIN ANALYZE derivation; END $$", calls=1, shared_buffer_hits=100,
                       total_ms=100.0, row_count=0)
        with_statement(large, "DO $$ BEGIN ANALYZE derivation; END $$", calls=1, shared_buffer_hits=50_000,
                       total_ms=500.0, row_count=0)
        code, lines = compare(small, large)
        self.assertEqual(code, 0, lines)
        self.assertTrue(any(line.startswith("2000-20000 c4 PASS 1.00 2 ") for line in lines), lines)
        self.assertIn("2000-20000 c4 10.00 per call q_linear", lines)
        self.assertFalse(any("ANALYZE" in line for line in lines), lines)

        small_bad = with_statement(passing_run(2_000), "q_bad", calls=10, shared_buffer_hits=1_000, row_count=10)
        large_bad = with_statement(passing_run(20_000), "q_bad", calls=10, shared_buffer_hits=4_000, row_count=10)
        code, lines = compare(small_bad, large_bad)
        self.assertEqual(code, 1)
        self.assertIn("2000-20000 c4 FAIL 4.00 2 q_bad", lines)

        small_zero = with_statement(passing_run(2_000), "UPDATE t SET x = 1", calls=10, shared_buffer_hits=1_000,
                                    row_count=0)
        large_zero = with_statement(passing_run(20_000), "UPDATE t SET x = 1", calls=100, shared_buffer_hits=10_000,
                                    row_count=0)
        code, lines = compare(small_zero, large_zero)
        self.assertEqual(code, 0, lines)

    def test_the_100000_pair_prints_its_own_lines(self):
        small = passing_run(20_000)
        large = passing_run(100_000)
        large["phase_measurements"]["wide"]["writer_transaction_ms_by_message_kind"]["record"] = metric(999_999.0)
        code, lines = compare(small, large)
        self.assertEqual(code, 0, lines)
        self.assertTrue(all(line.startswith("20000-100000 ") for line in lines), lines)
        self.assertEqual(sorted({line.split()[1] for line in lines}),
                         ["b1", "c1", "c2", "c3", "c4", "d1", "e1", "e2", "f", "g"])
        self.assertTrue(any(line.startswith("20000-100000 c1 PASS 1.00 1.25 graph writer") for line in lines), lines)

        slow_wide = passing_run(100_000)
        slow_wide["phase_measurements"]["wide"]["builds_per_second"] = 100.0
        code, lines = compare(passing_run(20_000), slow_wide)
        self.assertEqual(code, 1)
        self.assertTrue(any(line.startswith("20000-100000 b1 FAIL 0.83 0.85 ") for line in lines), lines)

        small_timer = passing_run(20_000)
        large_timer = passing_run(100_000)
        for entry in small_timer["phase_measurements"].values():
            entry["pass_ms_by_part"]["timer"] = metric(20.0)
        for entry in large_timer["phase_measurements"].values():
            entry["pass_ms_by_part"]["timer"] = metric(200.0)
        code, lines = compare(small_timer, large_timer)
        self.assertEqual(code, 1)
        self.assertTrue(any(line.startswith("20000-100000 d1 FAIL 2.00 1.5 timer pass mean") for line in lines), lines)


if __name__ == "__main__":
    unittest.main()
