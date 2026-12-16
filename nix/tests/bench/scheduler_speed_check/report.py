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
    startup = {"first_build_assignment_wall_ms": first_assignment}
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
    return f"startup {startup['first_build_assignment_wall_ms']} ms before the first build assignment"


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


def phase_total_per_build(total, builds):
    return total / builds if builds else None


def total_sample_sum(metrics):
    return sum(metric["sample_sum"] for metric in metrics.values())


def phase_ms_per_completed_build(phase):
    completed = phase["completed_builds"]
    admission_ms = phase["pass_ms_by_part"].get("kick", {"sample_sum": 0.0})["sample_sum"]
    return {
        "graph_writer_transaction_ms_per_completed_build":
            phase_total_per_build(total_sample_sum(phase["writer_transaction_ms_by_message_kind"]), completed),
        "admission_ms_per_queued_build": phase_total_per_build(admission_ms, phase["queued_builds"]),
        "scheduler_message_ms_per_build": phase_total_per_build(total_sample_sum(phase["scheduler_message_ms"]),
                                                                completed),
        "dispatch_session_ms": phase_total_per_build(total_sample_sum(phase["dispatch_milliseconds_by_step"]),
                                                     completed),
        "postgres_exec_ms_per_build": phase_total_per_build(phase["statement_execution_ms"], completed),
    }


def speed_run_table_lines(measurements):
    lines = [f"{'phase':<8} {'wall ms':>8} {'builds':>7} {'builds/s':>8} {'writer':>9} {'admission':>9} "
             f"{'actor':>9} {'dispatch':>9} {'sql':>9}  (ms per completed build, admission ms per admitted build)"]
    for name, phase in measurements["phase_measurements"].items():
        per_build = phase_ms_per_completed_build(phase).values()
        cells = " ".join(f"{'-':>9}" if value is None else f"{value:>9.2f}" for value in per_build)
        lines.append(f"{name:<8} {phase['phase_wall_time_ms']:>8} {phase['completed_builds']:>7} "
                     f"{phase['builds_per_second']:>8.1f} {cells}")
    return lines


def cache_query_failures(measurements):
    failures = []
    for kind, summary in measurements.get("cache_queries", {}).items():
        found, answered = summary["found_paths"], summary["answered_paths"]
        if found < answered:
            failures.append(f"Cache queries {kind}: the server found {found} of {answered} paths in answered "
                            "queries. Previous builds generated all of them.")
    return failures


def cache_query_lines(measurements):
    lines = []
    for kind, summary in measurements.get("cache_queries", {}).items():
        latency = summary["latency_ms"]
        lines.append(f"cache queries {kind}: {summary['queries']} queries, {summary['paths']} paths, "
                     f"{summary['found_paths']} found, {summary['failed_queries']} failed, "
                     f"p50 {latency['median']:.1f} ms, p95 {latency['percentile_95']:.1f} ms, "
                     f"max {latency['max_value']:.1f} ms")
    if "max_cache_queries_in_flight" in measurements:
        lines.append(f"cache queries in flight at most: {measurements['max_cache_queries_in_flight']}")
    return lines


def heap_memory_lines(measurements):
    memory = measurements.get("heap_memory")
    if not memory:
        return []
    return [f"peak of the server heap {memory['peak_server_heap_bytes'] / 1048576:.0f} MiB, "
            f"{memory['heap_bytes_per_derivation']} bytes per derivation from the start of the run"]


def upstream_cache_lines(measurements):
    upstream = measurements.get("upstream_cache")
    if not upstream:
        return []
    return ["upstream cache {requests} requests, {slow} waited 2 s".format(
        requests=upstream["request_count"], slow=upstream["two_second_delay_count"])]


def percentiles_text(latency):
    return f"p50 {latency['median']:.1f} p95 {latency['percentile_95']:.1f} max {latency['max_value']:.1f} ms"


def busy_workers_dispatch_lines(busy):
    if not busy:
        return []
    return [f"dispatch to busy workers: {busy['workers']}x{busy['slots_per_worker']} slots at "
            f"{busy['cpu_percent_per_build']:.0f}% CPU per build, {busy['excess_ready_builds']} ready builds beyond all slots, "
            f"slot freed to assigned {percentiles_text(busy['slot_freed_to_assigned_ms'])} "
            f"({busy['slot_freed_to_assigned_count']} slots), "
            f"ready to dispatched {percentiles_text(busy['ready_to_dispatched_percentiles_ms'])}, "
            f"{busy['steady_builds_per_second']:.1f} of {busy['optimal_builds_per_second']:.1f} builds/s, "
            f"wide phase {busy['wide_phase_wall_ms']} ms, optimal {busy['optimal_wide_phase_wall_ms']} ms"]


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
    failures += cache_query_failures(measurements)
    wall_limit = wall_time_limit_ms(baseline)
    if wall_limit is not None and measurements["wall_ms"] > wall_limit:
        failures.append(f"wall time: {measurements['wall_ms']} ms over {wall_limit} ms")
    return failures


def format_speed_summary(measurements, baseline, failures, busy=None):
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
    lines += speed_run_table_lines(measurements)
    lines += cache_query_lines(measurements)
    lines += heap_memory_lines(measurements)
    lines += upstream_cache_lines(measurements)
    lines += busy_workers_dispatch_lines(busy)
    lines.append("verdict: " + ("fail: " + "; ".join(failures) if failures else "pass"))
    return "\n".join(lines) + "\n"
