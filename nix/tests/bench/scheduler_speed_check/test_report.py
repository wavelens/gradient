# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import contextlib
import io
import json
import pathlib
import tempfile
import unittest

import write_report
import page
from report import compute_speed_report, divide_counts_by_builds, format_speed_summary, speed_check_failures

COUNTS = {"transactions": 40_000, "statements": 100_000}


def measurements(wall_ms=1000, builds=20_000):
    statement = {"query": "SELECT 1", "calls": 5, "total_ms": 1.5}
    return {"derivations": builds, "builds": builds, "workers": 16, "slots_per_worker": 128,
            "wall_ms": wall_ms,
            "simulated_build_duration_ms": 100,
            "analyze_ms": 30,
            "phases_ms": {"eval_reported": 10, "first_assignment": 50, "first_wide_assignment": 400,
                          "last_completion": 900, "evaluation_finished": 1000},
            "optimal_wall_ms": {"chain": 200, "wide": 100},
            "graph_measurement": {"strict_chain_derivations": 2, "wide_phase_derivation_count": builds - 2,
                                  "wide_dependency_levels": 1,
                                  "closure_size_summary": {"min": 200, "median": 1400, "max": 5400}},
            "steady_builds_per_second": 12.5,
            "counts": COUNTS,
            "top_statements": {"by_total_time": [statement], "by_calls": [dict(statement, query="SELECT 2")]}}


def chain_then_wide_run():
    run = measurements(wall_ms=50_000, builds=2_000)
    run["phases_ms"].update(first_assignment=15_000, first_wide_assignment=40_000, evaluation_finished=50_000)
    run["analyze_ms"] = 300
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
        self.assertEqual(distance["startup"], {"first_build_assignment_wall_ms": 15_000, "analyze_ms": 300})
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
        self.assertIn("startup 15000 ms before the first build assignment, ANALYZE 300 ms", summary)
        self.assertIn("chain phase 25000 ms, optimal 20000 ms, efficiency 80.0%, 25.0 ms overhead per hop", summary)
        self.assertIn("wide phase 10000 ms, optimal 2000 ms, efficiency 20.0%, 180.0 of 900.0 builds/s", summary)
        self.assertIn("total 50000 ms, optimal 22000 ms, efficiency 44.0%", summary)
        html = page.render_speed_check_page(run, baseline(), [])
        for expected in ["Distance from optimal", "first wide-phase assignment", "80.0%", "25.0", "180.0",
                         "900.0", "44.0%", "1400", "15000 ms before the first build assignment", "ANALYZE 300 ms"]:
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


if __name__ == "__main__":
    unittest.main()
