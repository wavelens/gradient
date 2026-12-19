/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, ElementRef, OnDestroy, computed, inject, signal, viewChild } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { NgTemplateOutlet } from '@angular/common';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute, RouterLink } from '@angular/router';
import { Subscription, forkJoin } from 'rxjs';
import { auditTime, filter } from 'rxjs/operators';
import { EvaluationsService } from '@core/services/evaluations.service';
import { LiveService } from '@core/services/live.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { type BuildOrigin, links, readBuildOrigin } from '@shared/routing';
import {
  BadgeComponent,
  BadgeSeverity,
  BreadcrumbComponent,
  ButtonComponent,
  CheckboxComponent,
  IconComponent,
  InputDirective,
  LoadStateComponent,
  SkeletonComponent,
} from '@gradient/ui/ui';
import { StatusIconComponent } from '@shared/ui';
import { isFindShortcut } from '@shared/log';
import { formatDuration, plural } from '@shared/text';
import { PHASE_SEVERITY, buildDuration, buildPhase, buildOutcomeLabel, type StatusPhase } from '@shared/evaluation';
import { BuildGraph, BuildStatus, DependencyGraphNode } from '@core/models';
import { type BuildColumnRow, type DependencySide, buildSideColumnRows, countBuildsByPhaseExcludingFocused, directNeighbours } from './dependency-tree-rows';

const ACTIVE_STATUSES = ['Building', 'Queued', 'Created'];

const PHASE_SUMMARY_LABEL: Record<StatusPhase, string> = {
  failure: 'failed',
  aborted: 'blocked or stopped',
  running: 'building',
  waiting: 'waiting',
  queued: 'queued',
  success: 'built',
};

const SIDE_TEXT: Record<DependencySide, { heading: string; empty: string }> = {
  dependencies: { heading: 'Dependencies', empty: 'This build has no dependencies.' },
  dependents: { heading: 'Dependents', empty: 'No other builds in this evaluation depend on this build.' },
};

@Component({
  selector: 'app-dependency-tree',
  standalone: true,
  imports: [
    NgTemplateOutlet,
    FormsModule,
    RouterLink,
    SkeletonComponent,
    LoadStateComponent,
    IconComponent,
    BadgeComponent,
    BreadcrumbComponent,
    ButtonComponent,
    CheckboxComponent,
    InputDirective,
    StatusIconComponent,
  ],
  host: { '(document:keydown)': 'focusBuildSearchOnFind($event)' },
  templateUrl: './dependency-tree.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './dependency-tree.component.scss',
})
export class DependencyTreeComponent implements OnDestroy {
  private route = inject(ActivatedRoute);
  private evalService = inject(EvaluationsService);
  private live = inject(LiveService);
  private crumbs = inject(BreadcrumbsService);
  private destroyRef = inject(DestroyRef);

  loading = signal(true);
  hasLoadedOnce = signal(false);
  readonly placeholders = Array.from({ length: 6 });
  loadError = signal<unknown>(null);

  projectName = '';
  buildId = signal('');
  private from = signal<BuildOrigin>({});
  private focusedEvaluation = signal<string | null>(null);
  breadcrumb = computed(() => this.crumbs.buildPage(this.projectName, this.from(), this.buildId(), 'Dependency tree'));

  private dependencies = signal<BuildGraph | null>(null);
  private dependents = signal<BuildGraph | null>(null);
  focused = computed(() => this.dependencies()?.nodes.find((node) => node.id === this.dependencies()!.root) ?? null);

  buildSearchText = signal('');
  private buildSearchInput = viewChild<ElementRef<HTMLInputElement>>('buildSearchInput');
  unfinishedOnly = signal(false);
  expandedGroupKeys = signal<ReadonlySet<string>>(new Set());
  currentTimeMs = signal(Date.now());

  sideColumns = computed(() => (['dependencies', 'dependents'] as const).map((side) => {
    const graph = side === 'dependencies' ? this.dependencies() : this.dependents();
    const search = this.buildSearchText();
    const rows = buildSideColumnRows(graph, side, search, this.unfinishedOnly());
    const emptyText = search.trim()
      ? 'No build names match the search.'
      : this.unfinishedOnly() && graph && directNeighbours(graph, side).length
        ? 'Every build in this column completed. Clear Hide built to show the list.'
        : SIDE_TEXT[side].empty;
    return {
      side,
      heading: SIDE_TEXT[side].heading,
      rows,
      direct: graph ? directNeighbours(graph, side).length : 0,
      total: graph ? graph.nodes.length - 1 : 0,
      truncated: graph?.truncated ?? false,
      summary: countBuildsByPhaseExcludingFocused(graph).map(({ phase, count }) => ({ phase, text: `${count} ${PHASE_SUMMARY_LABEL[phase]}` })),
      emptyText,
    };
  }));

  duplicatePackageNames = computed(() => {
    const seen = new Map<string, Set<string>>();
    for (const node of [...(this.dependencies()?.nodes ?? []), ...(this.dependents()?.nodes ?? [])]) {
      seen.set(node.name, (seen.get(node.name) ?? new Set()).add(node.id));
    }
    return new Set([...seen].filter(([, ids]) => ids.size > 1).map(([name]) => name));
  });

  focusedLogLink = computed(() => {
    const evaluation = this.focusedEvaluation() ?? this.from().evaluation;
    return evaluation ? links.evaluationLog(this.projectName, evaluation, { build: this.buildId() }) : null;
  });
  focusedClosureLink = computed(() => links.closure(this.projectName, 'build', this.buildId(), this.from()));

  private liveSub?: Subscription;
  private loadSub?: Subscription;
  private buildSub?: Subscription;
  private timerInterval?: ReturnType<typeof setInterval>;

  constructor() {
    this.route.paramMap.pipe(takeUntilDestroyed(this.destroyRef)).subscribe((params) => {
      this.projectName = params.get('project') || '';
      this.buildId.set(params.get('buildId') || '');
      this.from.set(readBuildOrigin(this.route.snapshot.queryParamMap));
      this.expandedGroupKeys.set(new Set());
      this.loadGraph();
    });
  }

  ngOnDestroy(): void {
    this.stopFollowing();
    this.loadSub?.unsubscribe();
    this.buildSub?.unsubscribe();
  }

  loadGraph(): void {
    this.loading.set(true);
    this.loadError.set(null);
    this.stopFollowing();
    this.loadSub?.unsubscribe();
    this.buildSub?.unsubscribe();
    this.focusedEvaluation.set(null);
    this.buildSub = this.evalService.getBuild(this.buildId()).subscribe({
      next: (build) => this.focusedEvaluation.set(build.evaluation),
      error: () => {},
    });
    this.loadSub = this.fetchBothDirections().subscribe({
      next: (graphs) => {
        this.applyGraphs(graphs);
        this.loading.set(false);
        this.hasLoadedOnce.set(true);
        this.startLiveUpdates();
        this.startTimer();
      },
      error: (error: unknown) => {
        this.loading.set(false);
        this.loadError.set(error);
      },
    });
  }

  focusBuildSearchOnFind(event: KeyboardEvent): void {
    const search = this.buildSearchInput()?.nativeElement;
    if (!search || event.altKey || !isFindShortcut(event) || document.activeElement === search) return;
    event.preventDefault();
    search.focus();
    search.select();
  }

  focusLink(node: DependencyGraphNode) {
    return node.build ? links.dependencyTreeLink(this.projectName, node.build, this.from()) : null;
  }

  groupKey(side: DependencySide, row: Extract<BuildColumnRow, { kind: 'group' }>): string {
    return `${side}:${row.label}`;
  }

  toggleGroup(key: string): void {
    this.expandedGroupKeys.update((keys) => {
      const next = new Set(keys);
      if (!next.delete(key)) next.add(key);
      return next;
    });
  }

  private fetchBothDirections() {
    return forkJoin({
      dependencies: this.evalService.getBuildGraph(this.buildId(), 'build_dependencies'),
      dependents: this.evalService.getBuildGraph(this.buildId(), 'same_evaluation_dependents'),
    });
  }

  private applyGraphs(graphs: { dependencies: BuildGraph; dependents: BuildGraph }): void {
    this.dependencies.set(graphs.dependencies);
    this.dependents.set(graphs.dependents);
  }

  private hasActiveBuild(): boolean {
    return [this.dependencies(), this.dependents()].some((graph) => graph?.nodes.some((node) => this.isActive(node.status)));
  }

  private startLiveUpdates(): void {
    if (!this.hasActiveBuild()) return;
    this.liveSub = this.live
      .connect(`/builds/${this.buildId()}/live`)
      .pipe(filter((e) => e.event !== 'build.progress'), auditTime(300))
      .subscribe(() => {
        this.loadSub?.unsubscribe();
        this.loadSub = this.fetchBothDirections().subscribe({
          next: (graphs) => {
            this.applyGraphs(graphs);
            if (!this.hasActiveBuild()) this.stopFollowing();
          },
        });
      });
  }

  private startTimer(): void {
    if (!this.hasActiveBuild()) return;
    this.timerInterval = setInterval(() => this.currentTimeMs.set(Date.now()), 1000);
  }

  private stopFollowing(): void {
    this.liveSub?.unsubscribe();
    this.liveSub = undefined;
    if (this.timerInterval) clearInterval(this.timerInterval);
    this.timerInterval = undefined;
  }

  private isActive(status?: string | null): boolean {
    return status != null && ACTIVE_STATUSES.includes(status);
  }

  protected readonly plural = plural;

  statusLabel(status?: string | null): string {
    return status ? buildOutcomeLabel(status as BuildStatus) : 'No build';
  }

  duration(node: DependencyGraphNode): string {
    if (node.status == null) return '';
    const ms = buildDuration({ ...node, status: node.status }, this.currentTimeMs());
    return ms == null ? '' : formatDuration(ms);
  }

  shortHash(node: DependencyGraphNode): string {
    return node.path.split('/').pop()!.slice(0, 7);
  }

  phase(status?: string | null): StatusPhase {
    return (status && buildPhase(status as BuildStatus)) || 'aborted';
  }

  statusSeverity(status?: string | null): BadgeSeverity {
    return PHASE_SEVERITY[this.phase(status)];
  }
}
