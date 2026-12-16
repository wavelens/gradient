# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import json
import pathlib
import sys

HERE = pathlib.Path(__file__).resolve().parent
sys.path[:0] = [str(HERE.parent / "evalbench"), str(HERE / ".." / ".." / ".." / "tools" / "evalbench-inspector")]

import page  # noqa: E402
import report  # noqa: E402
from summarize import publish  # noqa: E402


def main(argv):
    measurements_path, baseline_path, out_dir = argv
    busy_path = pathlib.Path(measurements_path).with_name("busy_workers_dispatch.json")
    try:
        measurements = json.loads(pathlib.Path(measurements_path).read_text())
        baseline = json.loads(pathlib.Path(baseline_path).read_text())
        busy = json.loads(busy_path.read_text()) if busy_path.exists() else None
    except (OSError, ValueError) as error:
        print(f"cannot read input: {error}", file=sys.stderr)
        return 1

    failures = report.speed_check_failures(measurements, baseline)
    out = pathlib.Path(out_dir)
    (out / "report").mkdir(parents=True, exist_ok=True)
    (out / "summary.json").write_text(json.dumps({
        "per_build": report.divide_counts_by_builds(measurements),
        "wall_ms": measurements["wall_ms"],
        "failures": failures,
        "distance_from_optimal": report.compute_speed_report(measurements),
    }, indent=2))
    summary = report.format_speed_summary(measurements, baseline, failures, busy)
    (out / "summary.txt").write_text(summary)
    (out / "report" / "index.html").write_text(page.render_speed_check_page(measurements, baseline, failures, busy))
    publish(out, out / "report" / "index.html", name="scheduler-speed")
    print(summary, end="")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
