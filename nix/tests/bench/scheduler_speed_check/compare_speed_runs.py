# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import json
import pathlib
import sys

import report

MAX_SQL_PREVIEW_CHARS = 80
MAX_BUFFER_HITS_PER_CALL = 1_000
MIN_SQL_STATEMENT_TIME_SHARE_FOR_BUFFER_GROWTH = 0.01


def make_exit_target_check(target_id, value, limits, key, label, digits=2):
    limit = limits[key]
    if value is None or isinstance(value, str):
        return "FAIL", f"{target_id} FAIL {value or 'none'} {limit:g} {label}"
    status = "PASS" if (value >= limit if key.endswith("_min") else value <= limit) else "FAIL"
    return status, f"{target_id} {status} {value:.{digits}f} {limit:g} {label}"


def check_ci_wall_time_target(run, limits):
    if run["cargo_profile"] != "test":
        return "SKIP", f"a SKIP (profile {run['cargo_profile']})"
    return make_exit_target_check("a", run["wall_ms"], limits, "committed_run_wall_ms_max", "total wall ms", 0)


def large_to_small_ratio(small, large):
    if small is None or large is None:
        return None
    if small:
        return large / small
    return 1.0 if not large else float("inf")


def large_run_statements_with_min_time_share(run):
    statements = run["all_statements"]
    total_ms = sum(statement["total_ms"] for statement in statements)
    return [statement for statement in statements
            if statement["total_ms"] >= total_ms * MIN_SQL_STATEMENT_TIME_SHARE_FOR_BUFFER_GROWTH]


def shared_buffer_hits_per_call_growth(small, large):
    small_statements = {statement["query"]: statement for statement in small["all_statements"] if statement["calls"]}
    growth = {}
    for statement in large_run_statements_with_min_time_share(large):
        hits_per_call = statement["shared_buffer_hits"] / statement["calls"]
        before = small_statements.get(statement["query"])
        if before:
            growth[statement["query"]] = large_to_small_ratio(before["shared_buffer_hits"] / before["calls"],
                                                              hits_per_call)
        elif hits_per_call > MAX_BUFFER_HITS_PER_CALL:
            growth[statement["query"]] = "new"
    return growth


def check_statement_buffer_growth(small, large, limits):
    growth = sorted(shared_buffer_hits_per_call_growth(small, large).items(),
                    key=lambda item: float("inf") if isinstance(item[1], str) else item[1],
                    reverse=True) or [("no statement in both runs", 1.0)]
    checks = [make_exit_target_check("c4", value, limits, "shared_buffer_hits_per_call_max",
                                     " ".join(query.split())[:MAX_SQL_PREVIEW_CHARS])
              for query, value in growth]
    return [check for check in checks if check[0] == "FAIL"] or checks[:1]


def all_timer_pass_entries(run):
    return [phase["pass_ms_by_part"]["timer"] for phase in run["phase_measurements"].values()
            if "timer" in phase["pass_ms_by_part"]] or [{"max_value": 0.0}]


def timer_pass_p95_ms(run):
    return max(timer.get("percentile_95", timer["max_value"]) for timer in all_timer_pass_entries(run))


def chain_efficiency(run):
    return report.compute_speed_report(run)["chain"]["efficiency_percent"] / 100


def writer_ms_per_derivation(run):
    return run["transaction_measurements"]["writer_ms"] / run["derivations"]


def median_chain_hop_ms(run):
    return run["latency_percentiles"]["chain_build_interval_ms"]["median"]


def get_exit_target_checks(small, large, limits):
    small_wide_ms_per_build = report.phase_ms_per_completed_build(small["phase_measurements"]["wide"])
    large_wide_ms = report.phase_ms_per_completed_build(large["phase_measurements"]["wide"])
    wide_phase_build_ms_ratios = {key: large_to_small_ratio(small_wide_ms_per_build[key], value)
                                  for key, value in large_wide_ms.items()}
    return [
        check_ci_wall_time_target(large, limits),
        make_exit_target_check("b1", large["phase_measurements"]["wide"]["builds_per_second"], limits,
                               "wide_builds_per_second_min", "wide phase builds/s", 1),
        make_exit_target_check("b2", large_wide_ms["graph_writer_transaction_ms_per_completed_build"], limits,
                               "wide_phase_graph_writer_ms_per_build_max", "graph writer ms per build", 1),
        make_exit_target_check("b2", large_wide_ms["admission_ms_per_queued_build"], limits,
                               "admission_ms_per_build_max", "admission ms per build", 1),
        make_exit_target_check("b2", large_wide_ms["scheduler_message_ms_per_build"], limits,
                               "scheduler_actor_ms_per_build_max", "scheduler actor ms per build", 1),
        make_exit_target_check("c1", wide_phase_build_ms_ratios["graph_writer_transaction_ms_per_completed_build"],
                               limits, "graph_writer_ratio_max", "graph writer ms per build ratio"),
        make_exit_target_check("c1", wide_phase_build_ms_ratios["admission_ms_per_queued_build"], limits,
                               "admission_ratio_max", "admission ms per build ratio"),
        make_exit_target_check("c2", wide_phase_build_ms_ratios["postgres_exec_ms_per_build"], limits,
                               "sql_statement_ms_per_build_ratio_max", "statement execution ms per build ratio"),
        make_exit_target_check("c2", wide_phase_build_ms_ratios["scheduler_message_ms_per_build"], limits,
                               "actor_ms_ratio_max", "scheduler actor ms per build ratio"),
        make_exit_target_check("c2", large_to_small_ratio(median_chain_hop_ms(small), median_chain_hop_ms(large)),
                               limits, "median_chain_hop_ratio_max", "chain hop median ratio"),
        make_exit_target_check("c3", large_wide_ms["dispatch_session_ms"], limits, "dispatch_ms_per_build_max",
                               "dispatch session ms per build", 1),
        make_exit_target_check("c3", wide_phase_build_ms_ratios["dispatch_session_ms"], limits,
                               "dispatch_session_ratio_max", "dispatch session ms per build ratio"),
        *check_statement_buffer_growth(small, large, limits),
        make_exit_target_check("d1", timer_pass_p95_ms(large), limits, "timer_pass_p95_ms_max",
                               "timer pass p95 ms", 1),
        make_exit_target_check("d1", max(timer["max_value"] for timer in all_timer_pass_entries(large)), limits,
                               "slowest_timer_pass_ms_max", "slowest timer pass ms", 1),
        make_exit_target_check("d1", large_to_small_ratio(timer_pass_p95_ms(small), timer_pass_p95_ms(large)),
                               limits, "timer_pass_p95_ms_ratio_max", "timer pass p95 ratio"),
        make_exit_target_check("e1", writer_ms_per_derivation(large), limits, "record_ms_per_derivation_max",
                               "record ms per derivation"),
        make_exit_target_check("e1", large_to_small_ratio(writer_ms_per_derivation(small),
                                                          writer_ms_per_derivation(large)),
                               limits, "record_ms_ratio_max", "record ms per derivation ratio"),
        make_exit_target_check("e2", large["transaction_measurements"]["max_transaction_ms"], limits,
                               "longest_record_ms_max", "longest record transaction ms", 1),
        make_exit_target_check("e2", large["latency_percentiles"]["chain_hop_percentiles_before_record_end"]
                               ["percentile_95"], limits, "chain_hop_p95_during_record_ms_max",
                               "chain hop p95 ms while records run", 1),
        make_exit_target_check("f", chain_efficiency(small), limits, "chain_efficiency_min",
                               f"chain efficiency at {small['derivations']} derivations"),
        make_exit_target_check("f", chain_efficiency(large), limits, "chain_efficiency_min",
                               f"chain efficiency at {large['derivations']} derivations"),
    ]


def main(argv):
    try:
        small, large, limits = (json.loads(pathlib.Path(path).read_text()) for path in argv)
    except (OSError, ValueError) as error:
        print(f"cannot read input: {error}", file=sys.stderr)
        return 1
    checks = get_exit_target_checks(small, large, limits)
    for _, line in checks:
        print(line)
    return 1 if any(status == "FAIL" for status, _ in checks) else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
