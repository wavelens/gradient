/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, ElementRef, Injector, OnDestroy, afterNextRender, computed, inject, signal, viewChild } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { NgTemplateOutlet } from '@angular/common';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute, RouterLink } from '@angular/router';
import { reloadOneAtATime } from '@shared/paging';
import { EMPTY, Subject, Subscription, auditTime, catchError, debounceTime, filter, forkJoin, merge, switchMap, tap } from 'rxjs';
import { apiPath } from '@core/services/api-path';
import { EvaluationsService } from '@core/services/evaluations.service';
import { LiveService } from '@core/services/live.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { type BuildOrigin, links, readBuildOrigin } from '@shared/routing';
import {
  BreadcrumbComponent,
  ButtonComponent,
  CheckboxComponent,
  IconComponent,
  InputDirective,
  LabelExplanationButtonComponent,
  LoadStateComponent,
  SkeletonComponent,
  TooltipDirective,
} from '@gradient/ui/ui';
import { StatusIconComponent } from '@shared/ui';
import { isFindShortcut } from '@shared/log';
import { formatDuration } from '@shared/text';
import { buildDuration, buildPhase, buildOutcomeLabel, buildStatusNameFromStatusCode, type StatusPhase } from '@shared/evaluation';
import { BuildGraph, BuildStatus, DependencyGraphNode } from '@core/models';
import {
  type DirectDependents,
  type FetchedDependencyGraph,
  addBuildGraph,
  compareRowsFailedFirst,
  dependencyUseHeadings,
  getDirectDependencyUse,
  directDependents,
  findShortestDerivationPath,
  getDirectDependencies,
  isBuilt,
} from './dependency-tree-rows';

const ACTIVE_STATUSES = ['Building', 'Queued', 'Created'];
const MAX_NAMED_DEPENDENTS = 8;

@Component({
  selector: 'app-dependency-tree',
  standalone: true,
  imports: [
    NgTemplateOutlet,
    FormsModule,
    RouterLink,
    LoadStateComponent,
    IconComponent,
    BreadcrumbComponent,
    ButtonComponent,
    CheckboxComponent,
    InputDirective,
    LabelExplanationButtonComponent,
    SkeletonComponent,
    StatusIconComponent,
    TooltipDirective,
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
  private injector = inject(Injector);
  private elementRef = inject<ElementRef<HTMLElement>>(ElementRef);

  loading = signal(true);
  loadError = signal<unknown>(null);
  readonly placeholders = Array.from({ length: 6 });
  protected readonly MAX_NAMED_DEPENDENTS = MAX_NAMED_DEPENDENTS;

  projectName = '';
  buildId = signal('');
  private from = signal<BuildOrigin>({});
  private buildEvaluationId = signal<string | null>(null);
  breadcrumb = computed(() => this.crumbs.buildPage(this.projectName, this.from(), this.buildId(), 'Dependency tree'));

  private graph = signal<FetchedDependencyGraph | null>(null);
  derivationPath = signal<readonly string[]>([]);
  directDependentsByDerivation = signal<ReadonlyMap<string, DirectDependents>>(new Map());
  private graphLoadedBuildIds = signal<ReadonlySet<string>>(new Set());
  failedDerivationIds = signal<ReadonlySet<string>>(new Set());

  routeBuildNode = computed(() => {
    const graph = this.graph();
    return graph?.nodes.get(graph.root) ?? null;
  });
  selectedBuildNode = computed(() => this.graph()?.nodes.get(this.derivationPath().at(-1) ?? '') ?? null);
  directDependents = computed(() => this.directDependentsByDerivation().get(this.derivationPath().at(-1) ?? '') ?? null);

  buildSearchText = signal('');
  private buildSearchInput = viewChild<ElementRef<HTMLInputElement>>('buildSearchInput');
  unfinishedOnly = signal(false);
  currentTimeMs = signal(Date.now());

  visibleColumns = computed(() => {
    const graph = this.graph();
    const path = this.derivationPath();
    if (!graph || !path.length) return [];
    const isVisibleUnderHideBuilt = (node: DependencyGraphNode) => !this.unfinishedOnly() || !isBuilt(node) || path.includes(node.id);
    const columnRows = (depth: number) =>
      (depth === 0 ? [graph.nodes.get(graph.root)!] : getDirectDependencies(graph, path[depth - 1])).filter(isVisibleUnderHideBuilt);
    const groupHeadings = (depth: number, nodes: DependencyGraphNode[]) => {
      const headings = new Map<string, string>();
      if (depth === 0) return headings;
      let previous: string | null = null;
      for (const node of nodes) {
        const heading = dependencyUseHeadings[getDirectDependencyUse(graph, path[depth - 1], node.id)];
        if (heading !== previous) headings.set(node.id, heading);
        previous = heading;
      }
      return headings;
    };
    const selected = graph.nodes.get(path.at(-1)!);
    return [...path, null]
      .map((selectedId, depth) => ({ selectedId, depth, nodes: columnRows(depth) }))
      .map(({ selectedId, depth, nodes }) => ({
        depth,
        selectedId,
        label: depth === 0 ? 'Build' : `Dependencies of ${graph.nodes.get(path[depth - 1])?.name}`,
        nodes,
        groupHeadingByNodeId: groupHeadings(depth, nodes),
        loading: selectedId === null && !!selected && this.shouldFetchDependencyGraph(selected),
        failed: selectedId === null && !!selected && this.failedDerivationIds().has(selected.id) && !graph.completeDependencyListIds.has(selected.id),
      }))
      .slice(-3);
  });

  matchedBuilds = computed(() => {
    const graph = this.graph();
    const query = this.buildSearchText().trim().toLowerCase();
    if (!graph || !query) return [];
    return [...graph.nodes.values()]
      .filter((node) => node.name.toLowerCase().includes(query) && (!this.unfinishedOnly() || !isBuilt(node)))
      .sort(compareRowsFailedFirst);
  });

  duplicatePackageNames = computed(() => {
    const seen = new Map<string, Set<string>>();
    for (const node of this.graph()?.nodes.values() ?? []) {
      seen.set(node.name, (seen.get(node.name) ?? new Set()).add(node.id));
    }
    return new Set([...seen].filter(([, ids]) => ids.size > 1).map(([name]) => name));
  });

  selectedBuildLogLink = computed(() => {
    const build = this.selectedBuildNode()?.build;
    const evaluation = this.buildEvaluationId() ?? this.from().evaluation;
    return build && evaluation ? links.evaluationLog(this.projectName, evaluation, { build }) : null;
  });
  selectedBuildClosureLink = computed(() => {
    const build = this.selectedBuildNode()?.build;
    return build ? links.closure(this.projectName, 'build', build, this.from()) : null;
  });

  private liveSub?: Subscription;
  private loadSub?: Subscription;
  private buildSub?: Subscription;
  private selectionSub?: Subscription;
  private selectedBuild$ = new Subject<DependencyGraphNode>();
  private timerInterval?: ReturnType<typeof setInterval>;

  constructor() {
    this.route.paramMap.pipe(takeUntilDestroyed(this.destroyRef)).subscribe((params) => {
      this.projectName = params.get('project') || '';
      this.buildId.set(params.get('buildId') || '');
      this.from.set(readBuildOrigin(this.route.snapshot.queryParamMap));
      this.loadGraph();
    });
  }

  ngOnDestroy(): void {
    this.stopFollowing();
    this.loadSub?.unsubscribe();
    this.buildSub?.unsubscribe();
    this.selectionSub?.unsubscribe();
  }

  loadGraph(): void {
    this.loading.set(true);
    this.loadError.set(null);
    this.stopFollowing();
    this.loadSub?.unsubscribe();
    this.buildSub?.unsubscribe();
    this.selectionSub?.unsubscribe();
    this.selectionSub = this.selectedBuild$
      .pipe(debounceTime(150), switchMap((node) => this.fetchDependentsAndGraph(node)))
      .subscribe();
    this.graph.set(null);
    this.derivationPath.set([]);
    this.directDependentsByDerivation.set(new Map());
    this.graphLoadedBuildIds.set(new Set([this.buildId()]));
    this.failedDerivationIds.set(new Set());
    this.buildEvaluationId.set(null);
    this.buildSub = this.evalService.getBuild(this.buildId()).subscribe({
      next: (build) => this.buildEvaluationId.set(build.evaluation),
      error: () => {},
    });
    this.loadSub = this.fetchBothDirections().subscribe({
      next: (graphs) => {
        this.applyGraphs(graphs);
        this.derivationPath.set([graphs.dependencies.root]);
        this.loading.set(false);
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
    if (!search || event.altKey || document.activeElement === search) return;
    const isTypingTarget = event.target instanceof HTMLElement && !!event.target.closest('input, textarea, [contenteditable]');
    if (!isFindShortcut(event) && (event.key !== '/' || isTypingTarget || event.ctrlKey || event.metaKey)) return;
    event.preventDefault();
    search.focus();
    search.select();
  }

  selectBuildRowInColumn(depth: number, node: DependencyGraphNode): void {
    this.selectDerivationAndFetchDependencies([...this.derivationPath().slice(0, depth), node.id]);
  }

  navigateColumnsWithArrowKeys(event: KeyboardEvent): void {
    if (this.buildSearchText().trim()) return;
    const path = this.derivationPath();
    const columns = this.visibleColumns();
    const current = columns.find((column) => column.depth === path.length - 1);
    const preview = columns.at(-1);
    if (!current || !preview) return;
    const index = current.nodes.findIndex((node) => node.id === path.at(-1));
    switch (event.key) {
      case 'ArrowUp':
      case 'ArrowDown': {
        const sibling = current.nodes[index + (event.key === 'ArrowDown' ? 1 : -1)];
        if (sibling) this.selectBuildRowInColumn(current.depth, sibling);
        break;
      }
      case 'ArrowRight':
        if (preview.nodes[0]) this.selectBuildRowInColumn(preview.depth, preview.nodes[0]);
        break;
      case 'ArrowLeft':
        if (path.length > 1) this.selectDerivationAndFetchDependencies(path.slice(0, -1));
        break;
      default:
        return;
    }
    event.preventDefault();
    afterNextRender(() => this.elementRef.nativeElement.querySelector<HTMLElement>('.build-row[aria-current="true"]')?.focus(), {
      injector: this.injector,
    });
  }

  goToSearchResult(node: DependencyGraphNode): void {
    const graph = this.graph();
    if (!graph) return;
    this.selectDerivationAndFetchDependencies(findShortestDerivationPath(graph, node.id) ?? [graph.root]);
    this.buildSearchText.set('');
  }

  canOpenNextColumn(node: DependencyGraphNode): boolean {
    return !!this.graph()?.directDependencyUsesByDerivation.get(node.id)?.size || this.shouldFetchDependencyGraph(node);
  }

  shouldFetchDependencyGraph(node: DependencyGraphNode): boolean {
    return !!node.build
      && !this.graph()?.completeDependencyListIds.has(node.id)
      && !this.graphLoadedBuildIds().has(node.build)
      && !this.failedDerivationIds().has(node.id);
  }

  retryDependentsAndDependencies(): void {
    const node = this.selectedBuildNode();
    if (!node) return;
    this.failedDerivationIds.update((ids) => new Set([...ids].filter((id) => id !== node.id)));
    this.selectDerivationAndFetchDependencies(this.derivationPath());
  }

  getDependencyTreeLink(node: DependencyGraphNode) {
    return node.build ? links.dependencyTreeLink(this.projectName, node.build, this.from()) : null;
  }

  private selectDerivationAndFetchDependencies(path: readonly string[]): void {
    this.derivationPath.set(path);
    const node = this.graph()?.nodes.get(path.at(-1)!);
    if (!node?.build || this.failedDerivationIds().has(node.id)) return;
    if (this.shouldFetchDependencyGraph(node) || !this.directDependentsByDerivation().has(node.id)) this.selectedBuild$.next(node);
  }

  private fetchDependentsAndGraph(node: DependencyGraphNode) {
    const build = node.build!;
    const dependents = this.directDependentsByDerivation().has(node.id)
      ? EMPTY
      : this.evalService.getBuildGraph(build, 'same_evaluation_dependents', 1).pipe(
        tap((graph) => this.directDependentsByDerivation.update((known) => new Map(known).set(node.id, directDependents(graph)))),
      );
    const dependencies = this.shouldFetchDependencyGraph(node)
      ? this.evalService.getBuildGraph(build, 'build_dependencies').pipe(
        tap((graph) => {
          this.graph.update((known) => addBuildGraph(known, graph));
          this.graphLoadedBuildIds.update((ids) => new Set(ids).add(build));
        }),
      )
      : EMPTY;
    return merge(dependents, dependencies).pipe(
      catchError(() => {
        this.failedDerivationIds.update((ids) => new Set(ids).add(node.id));
        return EMPTY;
      }),
    );
  }

  private fetchBothDirections() {
    return forkJoin({
      dependencies: this.evalService.getBuildGraph(this.buildId(), 'build_dependencies'),
      dependents: this.evalService.getBuildGraph(this.buildId(), 'same_evaluation_dependents', 1),
    });
  }

  private applyGraphs(graphs: { dependencies: BuildGraph; dependents: BuildGraph }): void {
    this.graph.update((known) => addBuildGraph(known, graphs.dependencies));
    this.directDependentsByDerivation.update((known) => new Map(known).set(graphs.dependents.root, directDependents(graphs.dependents)));
  }

  private hasActiveBuild(): boolean {
    return [...(this.graph()?.nodes.values() ?? [])].some((node) => this.isActive(node.status));
  }

  private startLiveUpdates(): void {
    if (!this.hasActiveBuild()) return;
    this.liveSub = this.live
      .connect(apiPath`builds/${this.buildId()}/live`)
      .pipe(
        filter((e) => e.event !== 'build.progress'),
        tap((e) => this.applyBuildStatusToNodes(e.content.build_id, buildStatusNameFromStatusCode(e.content.status))),
        auditTime(300),
        reloadOneAtATime(() => this.fetchBothDirections()),
      )
      .subscribe((graphs) => {
        this.applyGraphs(graphs);
        if (!this.hasActiveBuild()) this.stopFollowing();
      });
  }

  private applyBuildStatusToNodes(buildId: string | undefined, status: BuildStatus | undefined): void {
    if (!buildId || !status) return;
    this.graph.update((known) => {
      const node = [...(known?.nodes.values() ?? [])].find((candidate) => candidate.build === buildId);
      if (!known || !node || node.status === status) return known;
      return { ...known, nodes: new Map(known.nodes).set(node.id, { ...node, status }) };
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

  statusLabel(status?: string | null): string {
    return status ? buildOutcomeLabel(status as BuildStatus) : 'No build';
  }

  duration(node: DependencyGraphNode): string {
    if (node.status == null) return '';
    const ms = buildDuration({ ...node, status: node.status }, this.currentTimeMs());
    return ms == null ? '' : formatDuration(ms);
  }

  shortHash(node: DependencyGraphNode): string {
    return this.derivationStoreName(node).slice(0, 7);
  }

  derivationStoreName(node: DependencyGraphNode): string {
    return node.path.split('/').pop()!.replace(/\.drv$/, '');
  }

  phase(status?: string | null): StatusPhase {
    return (status && buildPhase(status as BuildStatus)) || 'aborted';
  }
}
