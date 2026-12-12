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


def render_speed_check_page(measurements, baseline, failures):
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
        f'<h2>Distance from optimal</h2><div class="card">{phase_speed_distance_table(measurements)}</div>'
        f'<h2>Counts</h2><div class="card">{counts_table(measurements, baseline)}</div>'
        f'<h2>Phases</h2><div class="card">{phase_timeline(measurements["phases_ms"])}</div>'
        f'<h2>Top statements by total time</h2><div class="card">{statements_table(top["by_total_time"])}</div>'
        f'<h2>Top statements by calls</h2><div class="card">{statements_table(top["by_calls"])}</div>'
        "</body></html>"
    )
