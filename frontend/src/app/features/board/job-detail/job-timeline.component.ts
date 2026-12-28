/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, ElementRef, OnDestroy, afterNextRender, computed, effect, inject, input, viewChild, ChangeDetectionStrategy } from '@angular/core';
import { CommonModule } from '@angular/common';
import * as echarts from 'echarts/core';
import { CustomChart } from 'echarts/charts';
import { GridComponent, TooltipComponent } from 'echarts/components';
import { SVGRenderer } from 'echarts/renderers';
import { EmptyStateComponent, ScrollRegionDirective } from '@gradient/ui/ui';
import { resolveChartTheme } from '@shared/ui';
import { ThemeService } from '@core/services/theme.service';
import { formatBytes, formatCount, formatDuration } from '@shared/text';
import { JobPhaseView } from '@core/models';

echarts.use([CustomChart, GridComponent, TooltipComponent, SVGRenderer]);

/// How deeply each span is nested, by walking `parent_seq` to the root.
export function depths(phases: JobPhaseView[]): number[] {
  const bySeq = new Map(phases.map(p => [p.seq, p]));
  return phases.map(p => {
    const visited = new Set([p.seq]);
    let cur = p;
    while (cur.parent_seq != null && !visited.has(cur.parent_seq)) {
      const parent = bySeq.get(cur.parent_seq);
      if (!parent) { break; }
      visited.add(parent.seq);
      cur = parent;
    }
    return visited.size - 1;
  });
}

export interface PhaseRow {
  seq: number;
  phase: string;
  depth: number;
  startMs: number;
  durationMs: number;
  /// Fraction of the job's whole span, so the bars and the table agree.
  share: number;
  paths: number;
  bytes: number;
}

export function phaseRows(phases: JobPhaseView[]): PhaseRow[] {
  if (phases.length === 0) { return []; }

  const depth = depths(phases);
  const total = Math.max(...phases.map(p => p.end_ms), 1);
  return phases.map((p, i) => ({
    seq: p.seq,
    phase: p.phase,
    depth: depth[i],
    startMs: p.start_ms,
    durationMs: p.end_ms - p.start_ms,
    share: (p.end_ms - p.start_ms) / total,
    paths: p.paths,
    bytes: p.bytes,
  }));
}

const PHASE_LABELS: Record<string, string> = {
  fetch: 'Fetch',
  push_inputs: 'Push inputs',
  eval_flake: 'Eval flake',
  eval_derivations: 'Eval derivations',
  eval_cache_pull: 'Eval-cache pull',
  eval_cache_push: 'Eval-cache push',
  known_derivations_wait: 'Known-derivations wait',
  drv_closure_push: 'Drv-closure push',
  prefetch: 'Prefetch',
  nar_fetch: 'NAR fetch',
  nar_import: 'NAR import',
  substitute_passthrough: 'Substitute passthrough',
  substitute_fetch: 'Substitute fetch',
  download: 'Download',
  build: 'Build',
  compress: 'Compress',
  upload_wait: 'Upload wait',
  nar_push: 'NAR push',
  cache_query_wait: 'Cache-query wait',
  program: 'Program run',
  last_input_commit_wait: 'Last-input wait',
  commit_download: 'Commit download',
  write_source_path: 'Write source path',
  load_flake_inputs: 'Load flake inputs',
  nar_compress: 'NAR compress',
  sending_nar_bytes: 'NAR send',
  nar_store_wait: 'NAR-store wait',
};

export function phaseLabel(phase: string): string {
  return PHASE_LABELS[phase] ?? phase;
}

export function phaseTooltipHtml(row: PhaseRow): string {
  const detail = [
    row.paths ? `${formatCount(row.paths)} paths` : null,
    row.bytes ? formatBytes(row.bytes) : null,
  ].filter(Boolean).join(', ');
  return `${echarts.format.encodeHTML(phaseLabel(row.phase))}<br/>${formatDuration(row.durationMs)} at +${formatDuration(row.startMs)}${detail ? `<br/>${detail}` : ''}`;
}

const NARROW_TIMELINE_PX = 480;

export function phaseLabelColumnWidth(hostWidth: number): number {
  return hostWidth < NARROW_TIMELINE_PX ? 96 : 152;
}

@Component({
  selector: 'gr-job-timeline',
  standalone: true,
  imports: [CommonModule, EmptyStateComponent, ScrollRegionDirective],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    @if (rows().length) {
      <div class="chart" #chart [style.height.px]="chartHeight()"></div>
      @if (!jobFinished()) {
        <p class="unfinished-note">More phases appear after job completion.</p>
      }

      <div class="phases-scroll" grScrollRegion>
      <table class="phases">
        <thead>
          <tr>
            <th>Phase</th>
            <th class="num job-board-table-cell-hidden-on-phone">Start</th>
            <th class="num">Duration</th>
            <th>Share</th>
            <th class="num job-board-table-cell-hidden-on-phone">Paths</th>
            <th class="num job-board-table-cell-hidden-on-phone">Size</th>
          </tr>
        </thead>
        <tbody>
          @for (r of rows(); track r.seq) {
            <tr>
              <td class="name" [style.padding-left.px]="8 + r.depth * 16">{{ label(r.phase) }}</td>
              <td class="num mono job-board-table-cell-hidden-on-phone">+{{ duration(r.startMs) }}</td>
              <td class="num mono">{{ duration(r.durationMs) }}</td>
              <td class="bar-cell"><div class="bar" [style.width.%]="r.share * 100"></div></td>
              <td class="num mono job-board-table-cell-hidden-on-phone">{{ r.paths ? count(r.paths) : '-' }}</td>
              <td class="num mono job-board-table-cell-hidden-on-phone">{{ r.bytes ? bytes(r.bytes) : '-' }}</td>
            </tr>
          }
        </tbody>
      </table>
      </div>
    } @else {
      <gr-empty-state icon="schedule" title="No timeline" message="Timings for each step arrive from the worker at job completion." flat />
    }
  `,
  styleUrl: './job-timeline.component.scss',
})
export class JobTimelineComponent implements OnDestroy {
  readonly phases = input.required<JobPhaseView[]>();
  readonly jobFinished = input(true);

  private readonly chartRef = viewChild<ElementRef<HTMLElement>>('chart');
  private readonly theme = inject(ThemeService);
  private chart: echarts.ECharts | null = null;

  readonly rows = computed(() => phaseRows(this.phases()));
  readonly duration = formatDuration;
  readonly bytes = formatBytes;
  readonly count = formatCount;
  readonly chartHeight = computed(() => Math.min(24 * this.rows().length + 48, 520));

  constructor() {
    afterNextRender(() => this.render());
    effect(() => {
      this.rows();
      this.theme.resolved();
      this.render();
    });
  }

  ngOnDestroy(): void {
    this.chart?.dispose();
    this.chart = null;
  }

  label(phase: string): string {
    return phaseLabel(phase);
  }

  private render(): void {
    const host = this.chartRef()?.nativeElement;
    const rows = this.rows();
    if (!host || rows.length === 0) { return; }

    this.chart ??= echarts.init(host, undefined, { renderer: 'svg' });
    const t = resolveChartTheme();
    const total = Math.max(...rows.map(r => r.startMs + r.durationMs), 1);
    const labelWidth = phaseLabelColumnWidth(host.clientWidth);

    this.chart.setOption({
      animation: !t.reducedMotion,
      grid: { left: labelWidth + 8, right: 24, top: 8, bottom: 28, containLabel: false },
      xAxis: {
        type: 'value',
        min: 0,
        max: total,
        axisLabel: { color: t.text, hideOverlap: true, formatter: (v: number) => formatDuration(v) },
        splitLine: { lineStyle: { color: t.grid } },
      },
      yAxis: {
        type: 'category',
        inverse: true,
        data: rows.map(r => `${' '.repeat(r.depth * 2)}${phaseLabel(r.phase)}`),
        axisLabel: { color: t.text, fontFamily: t.mono, width: labelWidth, overflow: 'truncate' },
        axisLine: { lineStyle: { color: t.border } },
        splitLine: { show: false },
      },
      tooltip: {
        backgroundColor: t.surface,
        borderColor: t.border,
        textStyle: { color: t.textStrong },
        formatter: (p: { dataIndex: number }) => phaseTooltipHtml(rows[p.dataIndex]),
      },
      series: [{
        type: 'custom',
        renderItem: (params: { dataIndex: number }, api: {
          value: (i: number) => number;
          coord: (p: [number, number]) => [number, number];
          size: (p: [number, number]) => [number, number];
        }) => {
          const idx = api.value(0);
          const start = api.coord([api.value(1), idx]);
          const end = api.coord([api.value(2), idx]);
          const height = (api.size([0, 1])[1] as number) * 0.6;
          const width = Math.max(end[0] - start[0], 1);
          return {
            type: 'rect',
            shape: { x: start[0], y: start[1] - height / 2, width, height },
            style: { fill: t.palette[rows[params.dataIndex].depth % t.palette.length] },
          };
        },
        encode: { x: [1, 2], y: 0 },
        data: rows.map((r, i) => [i, r.startMs, r.startMs + r.durationMs]),
      }],
    }, true);
    this.chart.resize();
  }
}
