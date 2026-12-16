# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

from html import escape

from gradient_evalbench import svg
from gradient_evalbench.report import CSS

import report


def table(head, rows):
    header = "".join(f"<th>{escape(h)}</th>" for h in head)
    body = "".join("<tr>" + "".join(f"<td>{escape(str(cell))}</td>" for cell in row) + "</tr>" for row in rows)
    return f"<table><tr>{header}</tr>{body}</table>"


def counts_table(measurements, baseline):
    limits = baseline["limits_per_build"]
    spreads = baseline.get("spread_per_build", {})
    rows = []
    for name, value in report.divide_counts_by_builds(measurements).items():
        limit = limits.get(name)
        change = "" if limit is None else f"{report.percent_difference_from_limit(value, limit):+.1f}%"
        spread = " to ".join(str(v) for v in spreads.get(name, []))
        rows.append([name, f"{value:.2f}", "" if limit is None else limit, change, spread])
    return table(["Count per build", "Value", "Limit", "Change", "Spread"], rows)


def phase_timeline(phases_ms):
    rows = [(name, ms, f"{name}: {ms} ms after the evaluation started") for name, ms in phases_ms.items()]
    return svg.bars(rows, unit=lambda ms: f"{ms / 1000:.1f} s")


def graph_statistics_paragraph(measurements):
    graph = measurements["graph_measurement"]
    closures = graph["closure_size_summary"]
    chain, wide, levels = (graph["strict_chain_derivations"], graph["wide_phase_derivation_count"],
                           graph["wide_dependency_levels"])
    minimum, median, maximum = closures["min"], closures["median"], closures["max"]
    duration = measurements["simulated_build_duration_ms"]
    return escape(f"{chain} chained derivations come first. Wide levels add {wide} derivations across {levels} levels. "
                  f"The input closure can include {minimum} to {maximum} derivations. The median is {median}. "
                  f"Simulated builds take {duration} ms each.")


def phase_speed_distance_table(measurements):
    distance = report.compute_speed_report(measurements)
    rows = []
    for phase in ("chain", "wide", "total"):
        values = distance[phase]
        overhead = values.get("server_overhead_per_hop_ms")
        rate = values.get("builds_per_second")
        rows.append([phase, values["phase_wall_time_ms"], values["optimal_wall_ms"],
                     f"{values['efficiency_percent']:.1f}%",
                     "" if overhead is None else f"{overhead:.1f}",
                     "" if rate is None else f"{rate:.1f} of {values['wide_phase_max_builds_per_second']:.1f}"])
    note = ("The optimal value is the wall time of a server with no added delay. Build slots and build time are the "
            "same. The chain phase is the interval from the first build assignment to the first wide-phase "
            "assignment. Startup is not part of the chain phase.")
    return (f"<p>{escape(report.startup_line(distance['startup']))}</p>"
            + table(["Phase", "Wall ms", "Optimal ms", "Efficiency", "Overhead per hop ms", "Builds/s of optimal"],
                    rows) + f"<p>{escape(note)}</p>")


def statements_table(rows):
    return table(["Statement", "Calls", "Total ms"], [[r["query"], r["calls"], f"{r['total_ms']:.1f}"] for r in rows])


def cache_query_section(measurements):
    summaries = measurements.get("cache_queries")
    if not summaries:
        return ""
    rows = []
    for kind, summary in summaries.items():
        latency = summary["latency_ms"]
        per_query = summary["paths"] / summary["queries"] if summary["queries"] else 0.0
        rows.append([kind, summary["queries"], f"{per_query:.1f}", f"{summary['found_paths']} of {summary['paths']}",
                     summary["failed_queries"], f"{latency['median']:.1f}", f"{latency['percentile_95']:.1f}",
                     f"{latency['max_value']:.1f}"])
    note = ("Simulated builds ask the server cache for the outputs of direct dependencies before they start. Workers "
            "ask the same way before they fetch inputs. Builds also send an extra query for up to 1,000 outputs "
            "across the dependency closure in one of 16 cases. The server can answer these queries from PostgreSQL "
            "while the scheduler is active. At most {max_in_flight} queries waited for a response at the same "
            "time.").format(max_in_flight=measurements.get("max_cache_queries_in_flight", 0))
    return (f'<h2>Cache queries during the run</h2><div class="card">'
            + table(["Query", "Queries", "Paths per query", "Found", "Failed", "p50 ms", "p95 ms", "Max ms"], rows)
            + f"<p>{escape(note)}</p></div>")


def render_timer_parts_table(measurements):
    rows = []
    for phase_name, phase in measurements["phase_measurements"].items():
        for label, entry in phase["pass_ms_by_part"].items():
            if label != "timer" and not label.startswith("timer."):
                continue
            count = entry.get("sample_count", 0)
            mean = entry.get("sample_sum", 0.0) / count if count else 0.0
            rows.append((entry["max_value"], [label, phase_name, count, f"{mean:.1f}", f"{entry['max_value']:.1f}"]))
    if not rows:
        return ""
    rows.sort(key=lambda row: row[0], reverse=True)
    note = ("Each row is one step of the scheduler's periodic timer pass in one phase of a run. The row named timer "
            "is the whole pass. Rows list the slowest step first.")
    return (f'<h2>Timer pass steps</h2><div class="card">'
            + table(["Step", "Phase", "Passes", "Mean ms", "Max ms"], [row for _, row in rows])
            + f"<p>{escape(note)}</p></div>")


def heap_memory_paragraph(measurements):
    memory = measurements.get("heap_memory")
    if not memory:
        return ""
    text = ("Server memory: heap peak for this run was {peak_mib:.0f} MiB. That is {per_derivation} bytes per "
            "derivation above the {before_mib:.0f} MiB before the run. Allocations on the server's own threads make "
            "up the count. Simulated workers and the test harness run on separate threads. Their allocations add "
            "nothing to the count. Peak sampling interval: 1 ms.").format(
                peak_mib=memory["peak_server_heap_bytes"] / 1048576,
                before_mib=memory["heap_bytes_before_run"] / 1048576,
                per_derivation=memory["heap_bytes_per_derivation"])
    return f"<p>{escape(text)}</p>"


def upstream_cache_paragraph(measurements):
    upstream = measurements.get("upstream_cache")
    if not upstream:
        return ""
    text = ("The upstream cache handled {requests} requests. {slow} of these requests waited 2 seconds. All requests "
            "get a 404 from the fake upstream after 100-200 ms. Requests wait 2 seconds in about 1 case out of 100. "
            "That wait equals the server's probe timeout.").format(
                requests=upstream["request_count"], slow=upstream["two_second_delay_count"])
    return f"<p>{escape(text)}</p>"


def percentile_cells(latency):
    return f"{latency['median']:.1f} / {latency['percentile_95']:.1f} / {latency['max_value']:.1f}"


def busy_workers_dispatch_section(busy):
    if not busy:
        return ""
    total_slots = busy["workers"] * busy["slots_per_worker"]
    scheduler_busy_ms = report.total_sample_sum(busy["scheduler_message_ms"])
    rows = [
        ["Workers x slots", f"{busy['workers']} x {busy['slots_per_worker']}"],
        ["CPU per build", f"{busy['cpu_percent_per_build']:.0f}%"],
        ["Ready builds beyond all slots", busy["excess_ready_builds"]],
        ["Slot freed to next assignment p50 / p95 / max ms",
         f"{percentile_cells(busy['slot_freed_to_assigned_ms'])} ({busy['slot_freed_to_assigned_count']} slots)"],
        ["Ready to dispatched p50 / p95 / max ms", percentile_cells(busy["ready_to_dispatched_percentiles_ms"])],
        ["Steady builds/s of optimal",
         f"{busy['steady_builds_per_second']:.1f} of {busy['optimal_builds_per_second']:.1f}"],
        ["Wide phase wall ms of optimal", f"{busy['wide_phase_wall_ms']} of {busy['optimal_wide_phase_wall_ms']}"],
        ["Most builds in progress", f"{busy['max_builds_in_progress']} of {total_slots}"],
        ["Scheduler busy ms", f"{scheduler_busy_ms:.1f}"],
    ]
    steps = [[step, entry["sample_count"], f"{entry['sample_sum']:.1f}",
              f"{entry['sample_sum'] / entry['sample_count'] if entry['sample_count'] else 0.0:.2f}",
              f"{entry['max_value']:.1f}"]
             for step, entry in busy["dispatch_milliseconds_by_step"].items()]
    job_steps = [[step, percentile_cells(latency)]
                 for step, latency in busy.get("step_duration_percentiles", {}).items()]
    note = ("Simulated workers report CPU usage every 10 seconds, same as real workers. Each running job adds the "
            "CPU share from this table to the report. A report can be up to 10 seconds stale. All wide builds become "
            "ready at once after the single chain build. The server must check all builds against the upstream cache "
            "first. Builds can start after that check and not before. The numbers in this table track dispatch, not "
            "cache checks. The delay from slot release to the next dispatch is the time from build completion on a "
            "worker to the next assignment on that worker. The test results exclude slots that become free after the "
            "last waiting build. Those slots have no corresponding dispatch. The job steps on each worker show where "
            "simulated jobs spend wall time.")
    return ('<h2>Dispatch to Busy Workers</h2><div class="card">'
            + table(["Measure", "Value"], rows)
            + table(["Dispatch step", "Calls", "Total ms", "Mean ms", "Max ms"], steps)
            + table(["Worker job step", "p50 / p95 / max ms"], job_steps)
            + f"<p>{escape(note)}</p></div>")


def render_speed_check_page(measurements, baseline, failures, busy=None):
    verdict = "Failed: " + escape("; ".join(failures)) if failures else "Passed"
    top = measurements["top_statements"]
    return (
        '<!doctype html><html><head><meta charset="utf-8"><title>Scheduler Speed Check</title>'
        f"<style>{CSS}</style></head><body><h1>Scheduler Speed Check</h1>"
        f'<p class="card">{verdict}</p>'
        f"<p>{measurements['derivations']} derivations, {measurements['workers']} workers with "
        f"{measurements['slots_per_worker']} slots, wall time {measurements['wall_ms']} ms, "
        f"{measurements['steady_builds_per_second']:.1f} builds per second in the steady phase.</p>"
        f"<p>{graph_statistics_paragraph(measurements)}</p>"
        f"{heap_memory_paragraph(measurements)}"
        f"{upstream_cache_paragraph(measurements)}"
        f'<h2>Distance from optimal</h2><div class="card">{phase_speed_distance_table(measurements)}</div>'
        f'<h2>Counts</h2><div class="card">{counts_table(measurements, baseline)}</div>'
        f"{busy_workers_dispatch_section(busy)}"
        f"{cache_query_section(measurements)}"
        f"{render_timer_parts_table(measurements)}"
        f'<h2>Phases</h2><div class="card">{phase_timeline(measurements["phases_ms"])}</div>'
        f'<h2>Top statements by total time</h2><div class="card">{statements_table(top["by_total_time"])}</div>'
        f'<h2>Top statements by calls</h2><div class="card">{statements_table(top["by_calls"])}</div>'
        "</body></html>"
    )
