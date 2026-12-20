/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, ElementRef, OnDestroy, afterNextRender, computed, effect, inject, input, signal, viewChild, ChangeDetectionStrategy } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Router } from '@angular/router';
import * as echarts from 'echarts/core';
import { LineChart } from 'echarts/charts';
import { GridComponent, TooltipComponent } from 'echarts/components';
import { SVGRenderer } from 'echarts/renderers';
import type { EChartsOption } from 'echarts';
import { TabSwitchComponent } from '@gradient/ui/ui';
import { ChartTheme, resolveChartTheme } from '@shared/ui';
import { ThemeService } from '@core/services/theme.service';
import { CpuRamStepPoint, FlatCoreCheckReason, OverlapCheck, PhaseOverlapSnapshot } from '@core/services/board.service';
import { PhaseMeasurement } from '@core/models';
import { formatDuration } from '@shared/text';
import { links } from '@shared/routing';

echarts.use([LineChart, GridComponent, TooltipComponent, SVGRenderer]);

export type ResourceUsageChartView = 'measured' | 'dispatch';

export interface UsageArea {
  label: string;
  dispatchedJobId: string | null;
  stepPoints: CpuRamStepPoint[];
  isViewedJob: boolean;
}

const CHART_AXIS_HIDE_WIDTH = 480;

const measuredOrAtDispatchTabOptions: { label: string; value: ResourceUsageChartView }[] = [
  { label: 'Measured', value: 'measured' },
  { label: 'At dispatch', value: 'dispatch' },
];

export const coreCheckReasonLabels: Record<FlatCoreCheckReason, string> = {
  no_worker_metrics: 'no worker metrics',
  no_build_assigned: 'no build assigned',
  no_running_build_with_phases: 'no running build with recorded phases',
  policy_without_core_saturation_rule: 'the policy has no core saturation rule',
};

export function phasesToStepPoints(phases: PhaseMeasurement[]): CpuRamStepPoint[] {
  let stepPointElapsedMs = 0;
  return phases.map((p) => {
    stepPointElapsedMs += p.duration_ms;
    return { at_ms: stepPointElapsedMs - p.duration_ms, cpu_millicores: p.avg_millicores, ram_mb: p.peak_ram_mb };
  });
}

export function usageAtTime(stepPoints: CpuRamStepPoint[], atMs: number): CpuRamStepPoint {
  return stepPoints.reduce((found, s) => (s.at_ms <= atMs ? s : found), { at_ms: atMs, cpu_millicores: 0, ram_mb: 0 });
}

export function runningBuildLabel(dispatchedJobId: string | null, runningBuildPackages: Record<string, string>): string {
  if (!dispatchedJobId) return 'Other build';
  return runningBuildPackages[dispatchedJobId] ?? dispatchedJobId.slice(0, 8);
}

export function formatSummaryDecimal(value: number): string {
  return String(Math.round(value * 10) / 10);
}

export function formatPeakSummary(s: PhaseOverlapSnapshot): string {
  const peakAndWorkerCoresText = `${formatSummaryDecimal(s.peaks.peak_cpu_millicores / 1000)}/${formatSummaryDecimal(s.worker_cpu_millicores / 1000)} cores`;
  const peakWorkerRamText = `${formatSummaryDecimal(s.peaks.peak_ram_mb / 1024)}/${formatSummaryDecimal(s.worker_ram_mb / 1024)} GB`;
  return `peak ${peakAndWorkerCoresText}, ${peakWorkerRamText}, ${formatSummaryDecimal(s.peaks.effective_parallel_builds)} parallel builds`;
}

export function buildResourceUsageChartOption(
  areas: UsageArea[],
  durationMs: number,
  workerLimits: Pick<PhaseOverlapSnapshot, 'worker_cpu_millicores' | 'worker_ram_mb'> | null,
  hideAxes: boolean,
  t: ChartTheme,
): EChartsOption {
  const areaSampleTimesMs = [...new Set([0, durationMs, ...areas.flatMap((a) => a.stepPoints.map((s) => s.at_ms))])]
    .filter((ms) => ms <= durationMs)
    .sort((a, b) => a - b);
  const usageSeries = areas.flatMap((area) => {
    const color = area.isViewedJob ? t.accent : t.muted;
    const areaSeriesStyle = {
      type: 'line' as const,
      name: area.label,
      step: 'end' as const,
      showSymbol: false,
      triggerLineEvent: true,
      cursor: area.dispatchedJobId ? 'pointer' : 'default',
      lineStyle: { color, width: 1 },
      itemStyle: { color },
      areaStyle: { color, opacity: area.isViewedJob ? 0.55 : 0.25 },
    };
    return [
      { ...areaSeriesStyle, xAxisIndex: 0, yAxisIndex: 0, stack: 'cpu', data: areaSampleTimesMs.map((ms) => [ms, usageAtTime(area.stepPoints, ms).cpu_millicores / 1000]) },
      { ...areaSeriesStyle, xAxisIndex: 1, yAxisIndex: 1, stack: 'ram', data: areaSampleTimesMs.map((ms) => [ms, usageAtTime(area.stepPoints, ms).ram_mb / 1024]) },
    ];
  });
  const workerLimitLineStyle = { type: 'line' as const, showSymbol: false, silent: true, lineStyle: { color: t.textStrong, type: 'dashed' as const, width: 1 } };
  const workerLimitSeries = workerLimits
    ? [
      { ...workerLimitLineStyle, name: 'Worker cores', xAxisIndex: 0, yAxisIndex: 0, data: [[0, workerLimits.worker_cpu_millicores / 1000], [durationMs, workerLimits.worker_cpu_millicores / 1000]] },
      { ...workerLimitLineStyle, name: 'Worker RAM', xAxisIndex: 1, yAxisIndex: 1, data: [[0, workerLimits.worker_ram_mb / 1024], [durationMs, workerLimits.worker_ram_mb / 1024]] },
    ]
    : [];
  const buildTimeXAxis = {
    type: 'value' as const,
    min: 0,
    max: durationMs,
    show: !hideAxes,
    axisLabel: { color: t.text, hideOverlap: true, formatter: (v: number) => formatDuration(v) },
    splitLine: { lineStyle: { color: t.grid } },
  };
  const buildUnitYAxis = (name: string) => ({
    type: 'value' as const,
    min: 0,
    name,
    show: !hideAxes,
    nameTextStyle: { color: t.text },
    axisLabel: { color: t.text },
    splitLine: { lineStyle: { color: t.grid } },
  });
  const isOtherBuildWithJobPage = areas.some((a) => a.dispatchedJobId);

  return {
    animation: !t.reducedMotion,
    grid: hideAxes
      ? [{ left: 4, right: 4, top: 8, height: '42%' }, { left: 4, right: 4, top: '54%', bottom: 4 }]
      : [{ left: 48, right: 16, top: 24, height: '34%' }, { left: 48, right: 16, top: '58%', bottom: 28 }],
    xAxis: [{ ...buildTimeXAxis, gridIndex: 0, axisLabel: { show: false } }, { ...buildTimeXAxis, gridIndex: 1 }],
    yAxis: [{ ...buildUnitYAxis('cores'), gridIndex: 0 }, { ...buildUnitYAxis('GB'), gridIndex: 1 }],
    tooltip: {
      trigger: 'axis',
      backgroundColor: t.surface,
      borderColor: t.border,
      textStyle: { color: t.textStrong },
      formatter: (params: unknown) => {
        const axisTooltipParams = params as { marker: string; seriesName: string; axisIndex: number; axisValue: number; value: [number, number] }[];
        const tooltipHtmlLines = axisTooltipParams
          .filter((p) => p.value[1] > 0)
          .map((p) => `${p.marker}${echarts.format.encodeHTML(p.seriesName)}: ${formatSummaryDecimal(p.value[1])} ${p.axisIndex === 0 ? 'cores' : 'GB'}`);
        return [
          `+${formatDuration(axisTooltipParams[0]?.axisValue ?? 0)}`,
          ...tooltipHtmlLines,
          ...(isOtherBuildWithJobPage ? ['Click an area to open the job of that build.'] : []),
        ].join('<br/>');
      },
    },
    series: [...usageSeries, ...workerLimitSeries],
  };
}

@Component({
  selector: 'gr-job-resource-chart',
  standalone: true,
  imports: [FormsModule, TabSwitchComponent],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    @if (availableTabs().length > 1) {
      <gr-tab-switch ariaLabel="Resource usage view" [options]="availableTabs()" [ngModel]="displayedView()" (ngModelChange)="selectedChartView.set($event)" />
    }
    @if (chartDurationMs() > 0) {
      <div class="chart" #chart [hidden]="chartDurationMs() <= 0"></div>
    }
    @if (displayedView() === 'dispatch' && phaseOverlapCheck(); as snapshot) {
      <p class="summary">{{ formatPeakSummary(snapshot) }}@if (snapshot.flat_reservation) {<span class="muted"> · this job: no recorded phases, flat reservation</span>}</p>
    }
    @if (schedulerOverlapCheck(); as check) {
      @if (check.kind === 'flat_core_check') {
        <p class="summary muted">At dispatch the scheduler used the flat core check: {{ coreCheckReasonLabels[check.reason] }}.</p>
      }
    }
  `,
  styleUrl: './job-resource-usage.component.scss',
})
export class JobResourceUsageComponent implements OnDestroy {
  readonly phases = input.required<PhaseMeasurement[]>();
  readonly schedulerOverlapCheck = input<OverlapCheck | null | undefined>(null);
  readonly runningBuildPackages = input<Record<string, string>>({});

  private readonly chartRef = viewChild<ElementRef<HTMLElement>>('chart');
  private readonly theme = inject(ThemeService);
  private readonly router = inject(Router);
  private chart: echarts.ECharts | null = null;

  protected readonly formatPeakSummary = formatPeakSummary;
  protected readonly coreCheckReasonLabels = coreCheckReasonLabels;
  readonly selectedChartView = signal<ResourceUsageChartView>('measured');

  readonly phaseOverlapCheck = computed(() => {
    const check = this.schedulerOverlapCheck();
    return check?.kind === 'phase_overlap' ? check : null;
  });

  readonly availableTabs = computed(() => measuredOrAtDispatchTabOptions.filter((o) =>
    o.value === 'measured' ? this.phases().length > 0 : this.phaseOverlapCheck() !== null));

  readonly displayedView = computed<ResourceUsageChartView>(() =>
    this.availableTabs().find((o) => o.value === this.selectedChartView())?.value ?? this.availableTabs()[0]?.value ?? 'measured');

  readonly selectedViewStackedAreas = computed<UsageArea[]>(() => {
    const snapshot = this.phaseOverlapCheck();
    if (this.displayedView() === 'dispatch' && snapshot) {
      return [
        ...snapshot.running_builds.map((b) => ({
          label: runningBuildLabel(b.dispatched_job, this.runningBuildPackages()),
          dispatchedJobId: b.dispatched_job,
          stepPoints: b.steps,
          isViewedJob: false,
        })),
        {
          label: snapshot.flat_reservation ? 'This job (no recorded phases, flat reservation)' : 'This job',
          dispatchedJobId: null,
          stepPoints: snapshot.candidate_steps,
          isViewedJob: true,
        },
      ];
    }
    return [{ label: 'This job', dispatchedJobId: null, stepPoints: phasesToStepPoints(this.phases()), isViewedJob: true }];
  });

  readonly chartDurationMs = computed(() => {
    const snapshot = this.phaseOverlapCheck();
    if (this.displayedView() === 'dispatch' && snapshot) return snapshot.duration_ms;
    return this.phases().reduce((sum, p) => sum + p.duration_ms, 0);
  });

  constructor() {
    afterNextRender(() => this.render());
    effect(() => {
      this.selectedViewStackedAreas();
      this.theme.resolved();
      this.render();
    });
  }

  ngOnDestroy(): void {
    this.chart?.dispose();
    this.chart = null;
  }

  private render(): void {
    const host = this.chartRef()?.nativeElement;
    if (!host || this.chartDurationMs() <= 0) return;

    if (!this.chart) {
      this.chart = echarts.init(host, undefined, { renderer: 'svg' });
      this.chart.on('click', (e) => {
        const clickedJobId = this.selectedViewStackedAreas()[Math.floor((e.seriesIndex ?? -1) / 2)]?.dispatchedJobId;
        if (clickedJobId) void this.router.navigateByUrl(links.boardJob(clickedJobId));
      });
    }
    this.chart.setOption(buildResourceUsageChartOption(
      this.selectedViewStackedAreas(),
      this.chartDurationMs(),
      this.displayedView() === 'dispatch' ? this.phaseOverlapCheck() : null,
      host.clientWidth < CHART_AXIS_HIDE_WIDTH,
      resolveChartTheme(),
    ), true);
    this.chart.resize();
  }
}
