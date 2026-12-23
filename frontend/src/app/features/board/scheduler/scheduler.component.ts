/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, OnInit, inject, signal, computed, ChangeDetectionStrategy } from '@angular/core';
import { CommonModule } from '@angular/common';
import { BoardService } from '@core/services/board.service';
import { CardGridComponent, LoadStateComponent, PopoverComponent, TableComponent, StatCardComponent } from '@gradient/ui/ui';
import { LabelHelpComponent, MetricChartComponent } from '@shared/ui';
import { firstLoad, requestFailedText } from '../first-load';
import { scoringRuleClassNameToReadableLabel, schedulerScoreDecimalPipeDigitsFormat } from '../scoring-rule-label';
import { formatDuration } from '@shared/text';
import { metricPointsTo24HourChartSeries } from '../hourly-metric-points-to-24-hour-slots';
import { MetricPoint, ScoringSummary, RuleDescription } from '@core/models';

const WHOLE_NUMBER = new Intl.NumberFormat('en-US', { maximumFractionDigits: 0 });

@Component({
  selector: 'app-board-scheduler',
  standalone: true,
  imports: [CommonModule, CardGridComponent, StatCardComponent, PopoverComponent, MetricChartComponent, LabelHelpComponent, TableComponent, LoadStateComponent],
  template: `
    <gr-load-state [loading]="first.loading()" [error]="first.error()" [empty]="!first.received()"
                   loadingMessage="Loading scheduler stats..." errorTitle="Failed to load scheduler stats" (retry)="retry()">
      <gr-card-grid class="kpis" min="180px">
        <gr-stat-card compact label="Scored assignments (24h)" valueExplanation="Jobs that the scheduler assigned to workers, across all projects. At most the 2,000 most recent assignments enter the count." [value]="summary()?.sample_size ?? failed" />
        <gr-stat-card compact label="Avg score" valueExplanation="The value is the mean scheduler score of job assignments across all projects in the last 24 hours. At most the 2,000 most recent assignments count." [value]="summary() === null ? failed : (summary()?.score_avg | number: scoreDigits)" />
        <gr-stat-card compact label="Min / Max" valueExplanation="Lowest and highest scheduler score for the job assignments that the scheduler made in the last 24 hours across all projects. Scores come from at most the 2,000 most recent assignments." [value]="summary() === null ? failed : (summary()?.score_min | number: '1.0-0') + ' / ' + (summary()?.score_max | number: '1.0-0')" />
      </gr-card-grid>

      <gr-metric-chart
        title="Wait breakdown (hourly avg): queue (excl. deps) vs dependency"
        doc="ui/job-board/"
        type="line"
        [series]="waitChart().series"
        [categories]="waitChart().categories"
        [colors]="['--gr-chart-cyan', '--gr-chart-purple']"
        [valueFormatter]="duration"
        [error]="wait() === null || deps() === null"
      ></gr-metric-chart>

      <gr-metric-chart
        title="Score distribution (24h)"
        doc="reference/scheduler-policies/"
        type="bar"
        [series]="histogramSeries()"
        [categories]="histogramCategories()"
        [colors]="['--gr-chart-purple']"
        [error]="summary() === null"
      ></gr-metric-chart>

      <h2>Per-rule mean contribution <gr-label-help doc="reference/scheduler-policies/" title="About the scoring rules" /></h2>
      <gr-table class="rules">
        <thead><tr><th>Rule</th><th class="num">Avg</th><th class="num">Min</th><th class="num">Max</th><th>Share</th></tr></thead>
        <tbody>
          @for (r of ruleRows(); track r.rule) {
            <tr>
              <td>
                {{ r.label }}
                @if (r.description) {
                  <button type="button" class="help" [attr.aria-label]="'Explain ' + r.label" aria-haspopup="dialog" [attr.aria-expanded]="rulePop.open() && activeRule()?.rule === r.rule" (click)="showHelp($event, r, rulePop)">?</button>
                }
              </td>
              <td class="num">{{ r.avg | number: scoreDigits }}</td>
              <td class="num">{{ r.min | number: scoreDigits }}</td>
              <td class="num">{{ r.max | number: scoreDigits }}</td>
              <td class="bar-cell"><div class="bar" [class.neg]="r.avg < 0" [style.width.%]="r.share"></div></td>
            </tr>
          } @empty {
            <tr><td colspan="5" class="muted">{{ summary() === null ? failed : 'No scored assignments in window.' }}</td></tr>
          }
        </tbody>
      </gr-table>

      <gr-popover #rulePop ariaLabel="Scheduler rule">
        @if (activeRule(); as a) {
          <div class="rule-help"><strong>{{ ruleLabel(a.rule) }}</strong> <span class="mono muted">{{ a.rule }}</span><p>{{ a.description }}</p></div>
        }
      </gr-popover>
    </gr-load-state>
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './scheduler.component.scss',
})
export class BoardSchedulerComponent implements OnInit {
  private board = inject(BoardService);
  protected first = firstLoad();

  protected readonly failed = requestFailedText;
  protected wait = signal<MetricPoint[] | null>(null);
  protected deps = signal<MetricPoint[] | null>(null);
  summary = signal<ScoringSummary | null>(null);
  private descriptions = signal<Map<string, string>>(new Map());
  activeRule = signal<RuleDescription | null>(null);

  readonly duration = formatDuration;

  waitChart = computed(() =>
    metricPointsTo24HourChartSeries([
      { name: 'queue wait (excl. deps)', points: this.wait() ?? [], pick: (p) => Math.round(p.avg), missing: null },
      { name: 'dependency wait', points: this.deps() ?? [], pick: (p) => Math.round(p.avg), missing: null },
    ]),
  );

  histogramCategories = computed(() =>
    (this.summary()?.histogram ?? []).map((b) => WHOLE_NUMBER.format(b.lo))
  );
  histogramSeries = computed(() => [
    { name: 'assignments', data: (this.summary()?.histogram ?? []).map((b) => b.count) },
  ]);

  protected readonly ruleLabel = scoringRuleClassNameToReadableLabel;
  protected readonly scoreDigits = schedulerScoreDecimalPipeDigitsFormat;

  ruleRows = computed(() => {
    const rules = this.summary()?.rules ?? [];
    const descriptions = this.descriptions();
    const maxAbs = Math.max(1e-9, ...rules.map((r) => Math.abs(r.avg)));
    return rules.map((r) => ({
      ...r,
      label: scoringRuleClassNameToReadableLabel(r.rule),
      share: (Math.abs(r.avg) / maxAbs) * 100,
      description: descriptions.get(r.rule) ?? '',
    }));
  });

  showHelp(event: Event, row: { rule: string; description: string }, popover: PopoverComponent): void {
    this.activeRule.set({ rule: row.rule, description: row.description });
    popover.toggle(event);
  }

  ngOnInit(): void {
    this.load();
  }

  retry(): void {
    this.first.restart();
    this.load();
  }

  private load(): void {
    this.board.getHourlyMetricPoints('dispatch.wait_ms').pipe(this.first.track()).subscribe((p) => this.wait.set(p));
    this.board.getHourlyMetricPoints('deps.wait_ms').pipe(this.first.track()).subscribe((p) => this.deps.set(p));
    this.board.getScoringSummary(24).pipe(this.first.track()).subscribe((s) => this.summary.set(s));
    this.board
      .getScoringRules()
      .pipe(this.first.track())
      .subscribe((rules) => this.descriptions.set(new Map(rules.map((r) => [r.rule, r.description]))));
  }
}
