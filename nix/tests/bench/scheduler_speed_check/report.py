# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

MAX_WALL_TIME_FACTOR = 3


def divide_counts_by_builds(measurements):
    builds = measurements["builds"]
    return {name: total / builds for name, total in measurements["counts"].items()}


def percent_difference_from_limit(value, limit):
    return (value - limit) / limit * 100 if limit else 0.0


def wall_time_limit_ms(baseline):
    reference = baseline.get("reference_wall_ms")
    return None if reference is None else reference * MAX_WALL_TIME_FACTOR


def speed_check_failures(measurements, baseline):
    per_build = divide_counts_by_builds(measurements)
    limits = baseline["limits_per_build"]
    failures = [f"{name}: no limit in baseline" for name in per_build if name not in limits]
    failures += [f"{name}: limit without a measured count" for name in limits if name not in per_build]
    failures += [
        f"{name}: {value:.2f} per build over limit {limits[name]}"
        for name, value in per_build.items()
        if name in limits and value > limits[name]
    ]
    wall_limit = wall_time_limit_ms(baseline)
    if wall_limit is not None and measurements["wall_ms"] > wall_limit:
        failures.append(f"wall time: {measurements['wall_ms']} ms over {wall_limit} ms")
    return failures


def format_speed_summary(measurements, baseline, failures):
    per_build = divide_counts_by_builds(measurements)
    limits = baseline["limits_per_build"]
    lines = [
        f"{name} {value:.2f}/{limits[name]} ({percent_difference_from_limit(value, limits[name]):+.1f}%)"
        if name in limits else f"{name} {value:.2f}/none"
        for name, value in per_build.items()
    ]
    reference = baseline.get("reference_wall_ms")
    if reference is None:
        lines.append(f"wall time {measurements['wall_ms']} ms, reference missing, wall verdict skipped")
    else:
        lines.append(f"wall time {measurements['wall_ms']} ms, reference {reference} ms")
    lines.append("verdict: " + ("fail: " + "; ".join(failures) if failures else "pass"))
    return "\n".join(lines) + "\n"
