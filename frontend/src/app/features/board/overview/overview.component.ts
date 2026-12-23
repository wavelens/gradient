/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, OnInit, computed, inject, signal, ChangeDetectionStrategy } from '@angular/core';
import { CommonModule } from '@angular/common';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { Observable, Subject, merge, tap } from 'rxjs';
import { BoardService } from '@core/services/board.service';
import { CardGridComponent, LoadStateComponent, StatCardComponent } from '@gradient/ui/ui';
import { LiveStatusComponent, MetricChartComponent, NoticeBannersComponent } from '@shared/ui';
import { reloadOneAtATime } from '@shared/paging';
import { firstLoad, requestFailedText } from '../first-load';
import { subscribeToBoardSocketWithReload } from '../board-socket';
import { MetricPoint } from '@core/models';
import { metricPointsTo24HourChartSeries } from '../hourly-metric-points-to-24-hour-slots';

const formatJobCountWithHiddenJobs = (shown: number, hidden: number): number | string =>
  hidden > 0 ? `${shown} (${hidden} on projects you can't view)` : shown;

@Component({
  selector: 'app-board-overview',
  standalone: true,
  imports: [CommonModule, CardGridComponent, StatCardComponent, MetricChartComponent, LoadStateComponent, LiveStatusComponent, NoticeBannersComponent],
  template: `
    <app-notice-banners [scope]="{ kind: 'server' }" />
    <gr-load-state [loading]="first.loading()" [error]="first.error()" [empty]="!first.received()"
                   loadingMessage="Loading overview..." errorTitle="Failed to load overview" (retry)="retry()">
      @if (connected() !== null) {
        <gr-live-status [connected]="!!connected()" />
      }
      <gr-card-grid class="kpis" min="180px">
        <gr-stat-card compact label="Connected workers" valueExplanation="Total number of worker machines across all projects with a current connection to the server." [value]="workers() ?? failed" />
        <gr-stat-card compact label="Pending jobs" valueExplanation="Jobs in the scheduler queue with no worker assigned yet plus evaluations that have not started make up this number in projects you can view." [value]="pending() ?? failed" />
        <gr-stat-card compact label="Running jobs" valueExplanation="Jobs that the scheduler assigned to a worker and that have no finish time yet, in projects you can view." [value]="active() ?? failed" />
      </gr-card-grid>

      <gr-metric-chart
        title="Builds completed per hour (24h)"
        doc="ui/job-board/"
        type="area"
        [series]="completedChart().series"
        [categories]="completedChart().categories"
        [colors]="['--gr-graph-success']"
        [error]="completed() === null"
      ></gr-metric-chart>
    </gr-load-state>
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './overview.component.scss',
})
export class BoardOverviewComponent implements OnInit {
  private board = inject(BoardService);
  protected first = firstLoad();
  protected connected = subscribeToBoardSocketWithReload(() => this.loadCounts());

  protected readonly failed = requestFailedText;

  workers = signal<number | null>(null);
  pending = signal<number | string | null>(null);
  active = signal<number | string | null>(null);
  completed = signal<MetricPoint[] | null>(null);
  completedChart = computed(() =>
    metricPointsTo24HourChartSeries([{ name: 'completed', points: this.completed() ?? [], pick: (p) => p.count, missing: 0 }]),
  );

  private countsReload = new Subject<void>();

  constructor() {
    this.countsReload.pipe(reloadOneAtATime(() => this.requestCounts()), takeUntilDestroyed()).subscribe();
  }

  private requestCounts(): Observable<unknown> {
    return merge(
      this.board.getWorkers().pipe(this.first.track(), tap((workers) => this.workers.set(workers.length))),
      this.board.getJobCounts().pipe(this.first.track(), tap((counts) => {
        this.pending.set(formatJobCountWithHiddenJobs(counts.pending, counts.other_pending));
        this.active.set(formatJobCountWithHiddenJobs(counts.running, counts.other_running));
      })),
    );
  }

  ngOnInit(): void {
    this.load();
  }

  retry(): void {
    this.first.restart();
    this.load();
  }

  private load(): void {
    this.loadCounts();
    this.board
      .getHourlyMetricPoints('builds.completed')
      .pipe(this.first.track())
      .subscribe((points) => this.completed.set(points));
  }

  private loadCounts(): void {
    this.countsReload.next();
  }
}
