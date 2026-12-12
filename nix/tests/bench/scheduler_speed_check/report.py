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


def phase_speed_report(actual_ms, optimal_ms):
    return {"phase_wall_time_ms": actual_ms, "optimal_wall_ms": optimal_ms,
            "efficiency_percent": optimal_ms / actual_ms * 100 if actual_ms else 0.0}


def compute_speed_report(measurements):
    first_assignment = measurements["phases_ms"]["first_assignment"]
    boundary = measurements["phases_ms"]["first_wide_assignment"]
    optimal = measurements["optimal_wall_ms"]
    graph = measurements["graph_measurement"]
    startup = {"first_build_assignment_wall_ms": first_assignment, "analyze_ms": measurements["analyze_ms"]}
    chain_ms = boundary - first_assignment
    chain = phase_speed_report(chain_ms, optimal["chain"])
    chain["server_overhead_per_hop_ms"] = (chain_ms - optimal["chain"]) / graph["strict_chain_derivations"]
    wide_ms = measurements["wall_ms"] - boundary
    wide = phase_speed_report(wide_ms, optimal["wide"])
    wide_builds = graph["wide_phase_derivation_count"]
    wide["builds_per_second"] = wide_builds / wide_ms * 1000 if wide_ms else 0.0
    wide["wide_phase_max_builds_per_second"] = wide_builds / optimal["wide"] * 1000 if optimal["wide"] else 0.0
    return {"startup": startup, "chain": chain, "wide": wide,
            "total": phase_speed_report(measurements["wall_ms"], optimal["chain"] + optimal["wide"])}


def startup_line(startup):
    return (f"startup {startup['first_build_assignment_wall_ms']} ms before the first build assignment, "
            f"ANALYZE {startup['analyze_ms']} ms")


def phase_speed_gap_lines(distance):
    startup, chain, wide, total = distance["startup"], distance["chain"], distance["wide"], distance["total"]
    return [
        startup_line(startup),
        f"chain phase {chain['phase_wall_time_ms']} ms, optimal {chain['optimal_wall_ms']} ms, "
        f"efficiency {chain['efficiency_percent']:.1f}%, {chain['server_overhead_per_hop_ms']:.1f} ms overhead per hop",
        f"wide phase {wide['phase_wall_time_ms']} ms, optimal {wide['optimal_wall_ms']} ms, "
        f"efficiency {wide['efficiency_percent']:.1f}%, {wide['builds_per_second']:.1f} of "
        f"{wide['wide_phase_max_builds_per_second']:.1f} builds/s",
        f"total {total['phase_wall_time_ms']} ms, optimal {total['optimal_wall_ms']} ms, "
        f"efficiency {total['efficiency_percent']:.1f}%",
    ]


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
    lines += phase_speed_gap_lines(compute_speed_report(measurements))
    lines.append("verdict: " + ("fail: " + "; ".join(failures) if failures else "pass"))
    return "\n".join(lines) + "\n"
