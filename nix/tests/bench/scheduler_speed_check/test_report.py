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
from report import divide_counts_by_builds, format_speed_summary, speed_check_failures

COUNTS = {"transactions": 40_000, "statements": 100_000}


def measurements(wall_ms=1000, builds=20_000):
    statement = {"query": "SELECT 1", "calls": 5, "total_ms": 1.5}
    return {"derivations": builds, "builds": builds, "workers": 16, "slots_per_worker": 128,
            "wall_ms": wall_ms,
            "phases_ms": {"eval_reported": 10, "first_assignment": 50, "last_completion": 900,
                          "evaluation_finished": 1000},
            "steady_builds_per_second": 12.5,
            "counts": COUNTS,
            "top_statements": {"by_total_time": [statement], "by_calls": [dict(statement, query="SELECT 2")]}}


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

    def test_page_shows_value_baseline_and_change(self):
        html = page.render_speed_check_page(measurements(), baseline({"transactions": 1.6, "statements": 5}), [])
        for expected in ["2.00", "1.6", "+25.0%", "1.8 to 2.1", "evaluation_finished", "SELECT 1", "SELECT 2",
                         "Top statements by total time", "Top statements by calls"]:
            self.assertIn(expected, html)


if __name__ == "__main__":
    unittest.main()
