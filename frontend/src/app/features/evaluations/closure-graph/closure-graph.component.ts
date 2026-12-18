/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import {
  Component, OnInit, OnDestroy, inject, signal, computed,
  ViewChild, ElementRef, NgZone, ChangeDetectorRef, DestroyRef,
  ChangeDetectionStrategy
} from '@angular/core';
import { CommonModule } from '@angular/common';
import { ActivatedRoute, Router } from '@angular/router';
import { FormsModule } from '@angular/forms';
import { EvaluationsService } from '@core/services/evaluations.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { type BuildOrigin, readBuildOrigin } from '@shared/routing';
import {
  BadgeComponent,
  BreadcrumbComponent,
  EmptyStateComponent,
  IconComponent,
  LoadStateComponent,
  LoadingSpinnerComponent,
  TabSwitchComponent,
} from '@gradient/ui/ui';
import { Subscription } from 'rxjs';
import { formatBytes, packageNameFromDerivationPath, plural } from '@shared/text';
import { evaluationTitle } from '@shared/evaluation';
import { observeElementResizeUntilDestroyed } from '../observe-element-resize-until-destroyed';
import { buildClosureSankey, contributesTo, SankeyNode, SankeyLink } from './closure-aggregate';
import { ClosureGraph } from '@core/models';

const TOP_N = 60;
const SVG_NS = 'http://www.w3.org/2000/svg';
const BRANCH_COLORS = ['orange', 'cyan', 'pink', 'purple', 'teal'].map((hue) => `var(--gr-chart-${hue})`);
const ROOT_FILL = 'var(--gr-text-secondary)';
const OTHERS_FILL = 'var(--gr-text-muted)';
const MIN_SCALE = 0.02;
const MAX_SCALE = 4;
const NODE_WIDTH = 14;
const NODE_PADDING = 28;
const ROW_HEIGHT = 56;
const COLUMN_WIDTH = 320;
const MIN_PACKAGE_BOX_HEIGHT = 4;
const MIN_DIAGRAM_WIDTH_FOR_HEIGHT_ONLY_FIT = 576;

type ClosureType = 'runtime' | 'build';
type LaidNode = SankeyNode & { x0: number; x1: number; y0: number; y1: number; depth: number };
type LaidLink = { source: LaidNode; target: LaidNode; width?: number; value: number; y0: number; y1: number };

function linkBandPath(l: LaidLink): string {
  const x0 = l.source.x1;
  const x1 = l.target.x0;
  const xm = (x0 + x1) / 2;
  const h = Math.max(0.5, (l.width ?? 1) / 2);
  return `M${x0},${l.y0 - h}C${xm},${l.y0 - h} ${xm},${l.y1 - h} ${x1},${l.y1 - h}` +
    `L${x1},${l.y1 + h}C${xm},${l.y1 + h} ${xm},${l.y0 + h} ${x0},${l.y0 + h}Z`;
}

@Component({
  selector: 'app-closure-graph',
  standalone: true,
  imports: [
    CommonModule,
    FormsModule,
    EmptyStateComponent,
    LoadStateComponent,
    LoadingSpinnerComponent,
    IconComponent,
    BadgeComponent,
    BreadcrumbComponent,
    TabSwitchComponent,
  ],
  templateUrl: './closure-graph.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './closure-graph.component.scss',
})
export class ClosureGraphComponent implements OnInit, OnDestroy {
  private route = inject(ActivatedRoute);
  private router = inject(Router);
  private crumbs = inject(BreadcrumbsService);
  private evalService = inject(EvaluationsService);
  private zone = inject(NgZone);
  private cdr = inject(ChangeDetectorRef);
  private destroyRef = inject(DestroyRef);
  private graphLoadSub?: Subscription;

  @ViewChild('svgEl') svgRef!: ElementRef<SVGSVGElement>;
  @ViewChild('graphEl') graphRef!: ElementRef<SVGGElement>;

  loading = signal(true);
  hasLoadedOnce = signal(false);
  private resizeObservedSvg: SVGSVGElement | null = null;
  loadError = signal<unknown>(null);
  truncated = signal(false);
  rootName = signal('');
  totalLabel = signal('');
  nodeCount = signal(0);

  scale = signal(1);
  tx = signal(0);
  ty = signal(0);
  transform = computed(() => `translate(${this.tx()},${this.ty()}) scale(${this.scale()})`);

  projectName = '';
  private from = signal<BuildOrigin>({});
  breadcrumb = computed(() =>
    this.kind === 'eval'
      ? this.crumbs.buildEvaluationPageBreadcrumbs(this.projectName, this.id, this.from().task, { label: 'Closure' })
      : this.crumbs.buildPage(this.projectName, this.from(), this.id, 'Closure'),
  );
  kind = '';
  id = '';
  closureType = signal<ClosureType>('runtime');
  drawnClosureType = signal<ClosureType>('runtime');
  typeLabel = computed(() => (this.drawnClosureType() === 'build' ? 'Build closure' : 'Runtime closure'));
  readonly closureTypeOptions: { label: string; value: ClosureType }[] = [
    { label: 'Runtime', value: 'runtime' },
    { label: 'Build time', value: 'build' },
  ];
  hovered = signal<{ name: string; consumers: number } | null>(null);
  protected readonly plural = plural;

  private graph: ClosureGraph | null = null;
  private nodeEls = new Map<string, SVGElement[]>();
  private linkEls: { el: SVGPathElement; source: string; target: string }[] = [];
  private nodeToConsumer = new Map<string, string>();
  private incomingDependencyIdsByNode = new Map<string, string[]>();
  private highlightedNodeId: string | null = null;

  private bounds = { minX: 0, minY: 0, maxX: 0, maxY: 0 };
  private isPanning = false;
  private panStart = { x: 0, y: 0, tx: 0, ty: 0 };

  ngOnInit(): void {
    document.documentElement.style.overflow = 'hidden';
    document.body.style.overflow = 'hidden';
    this.projectName = this.route.snapshot.paramMap.get('project') || '';
    this.kind = this.route.snapshot.paramMap.get('kind') || 'build';
    this.id = this.route.snapshot.paramMap.get('id') || '';
    this.closureType.set(this.route.snapshot.queryParamMap.get('type') === 'build' ? 'build' : 'runtime');
    this.from.set(readBuildOrigin(this.route.snapshot.queryParamMap));
    this.load();
  }

  ngOnDestroy(): void {
    document.documentElement.style.overflow = '';
    document.body.style.overflow = '';
    this.graphLoadSub?.unsubscribe();
  }

  selectClosureType(type: ClosureType): void {
    if (type === this.closureType()) return;
    this.closureType.set(type);
    void this.router.navigate([], {
      relativeTo: this.route,
      queryParams: { type: type === 'build' ? 'build' : null },
      queryParamsHandling: 'merge',
      replaceUrl: true,
    });
    this.load();
  }

  load(): void {
    this.loading.set(true);
    this.loadError.set(null);
    const isEval = this.kind === 'eval';
    const req = this.closureType() === 'build'
      ? (isEval ? this.evalService.getEvalClosure(this.id) : this.evalService.getBuildClosure(this.id))
      : (isEval ? this.evalService.getEvalRuntimeClosure(this.id) : this.evalService.getBuildRuntimeClosure(this.id));
    if (isEval) {
      this.evalService.getEvaluation(this.id).subscribe({ next: (evaluation) => this.rootName.set(evaluation.task_display_name || evaluation.task_name || evaluationTitle(evaluation)) });
    } else {
      this.evalService.getBuild(this.id).subscribe({
        next: (build) => {
          this.rootName.set(packageNameFromDerivationPath(build.derivation_path));
          if (!this.from().evaluation) this.from.update((from) => ({ ...from, evaluation: build.evaluation }));
        },
        error: () => {},
      });
    }
    this.graphLoadSub?.unsubscribe();
    this.graphLoadSub = req.subscribe({
      next: (g) => {
        this.drawnClosureType.set(this.closureType());
        this.nodeCount.set(g.node_count);
        this.truncated.set(g.truncated);
        this.totalLabel.set(formatBytes(g.total_size_bytes ?? 0));
        const root = g.nodes.find((n) => g.roots.includes(n.id));
        if (!isEval && root) this.rootName.set(root.name);
        this.loading.set(false);
        this.hasLoadedOnce.set(true);
        this.cdr.detectChanges();
        setTimeout(() => this.render(g), 0);
      },
      error: (error: unknown) => {
        this.loading.set(false);
        this.loadError.set(error);
      },
    });
  }

  private async render(graph: ClosureGraph): Promise<void> {
    const group = this.graphRef?.nativeElement;
    const svg = this.svgRef?.nativeElement;
    if (!group || !svg || !graph.nodes.length) return;
    this.graph = graph;
    const model = buildClosureSankey(graph, TOP_N);

    const { sankey, sankeyRight } = await import('d3-sankey');

    this.zone.runOutsideAngular(() => {
      try {
        const probeWidth = svg.clientWidth || 1200;

        const layout = (width: number, height: number) => {
          const laid = sankey<SankeyNode, SankeyLink>()
            .nodeId((d) => d.id)
            .nodeWidth(NODE_WIDTH)
            .nodePadding(NODE_PADDING)
            .nodeAlign(sankeyRight)
            .nodeSort(null)
            .linkSort(null)
            .extent([[1, 6], [width - 1, height - 6]])({
            nodes: model.nodes.map((n) => ({ ...n, fixedValue: Math.max(1, n.subtreeSizeBytes) })),
            links: model.links.map((l) => ({ ...l, value: Math.max(1, l.value) })),
          });
          // d3-sankey x positions use a divisor of column count minus 1. A closure with one column (a package with no dependencies) can get an x position of NaN. Place that column in the center in this case.
          for (const node of laid.nodes) {
            if (Number.isFinite(node.x0)) continue;
            node.x0 = (width - NODE_WIDTH) / 2;
            node.x1 = node.x0 + NODE_WIDTH;
          }
          return laid;
        };

        // Probe pass derives the column layout; size the canvas to the densest
        // column so every band gets room, and widen columns to stay legible.
        const probe = layout(probeWidth, 1000);
        const perLayer = new Map<number, number>();
        for (const n of probe.nodes as { layer?: number }[]) perLayer.set(n.layer ?? 0, (perLayer.get(n.layer ?? 0) ?? 0) + 1);
        const columns = Math.max(...perLayer.keys()) + 1;
        const densest = Math.max(...perLayer.values());
        const width = Math.max(probeWidth, columns * COLUMN_WIDTH);
        const height = Math.max(480, densest * ROW_HEIGHT);
        const { nodes, links } = layout(width, height);

        this.build(group, nodes as LaidNode[], links as unknown as LaidLink[], width);
        this.bounds = { minX: 0, minY: 0, maxX: width, maxY: height };
      } catch {
        this.zone.run(() => this.loadError.set('Unable to render closure diagram'));
        return;
      }
    });
    this.fitToScreen();
    if (svg === this.resizeObservedSvg) return;
    this.resizeObservedSvg = svg;
    observeElementResizeUntilDestroyed(svg, this.destroyRef, () => this.fitToScreen());
  }

  private build(
    group: SVGGElement,
    nodes: LaidNode[],
    links: LaidLink[],
    width: number,
  ): void {
    this.clearHighlight();
    group.innerHTML = '';
    this.nodeEls.clear();
    this.linkEls = [];
    this.nodeToConsumer.clear();
    this.incomingDependencyIdsByNode.clear();

    const linkLayer = document.createElementNS(SVG_NS, 'g');
    for (const l of links) {
      const path = document.createElementNS(SVG_NS, 'path');
      path.setAttribute('d', linkBandPath(l));
      path.style.setProperty('fill', this.fill(l.source));
      path.appendChild(this.titleEl(`${l.source.name} -> ${l.target.name}\n${formatBytes(l.value)}`));
      path.addEventListener('mouseenter', () => this.highlight(l.source));
      path.addEventListener('mouseleave', () => this.clearHighlight());
      linkLayer.appendChild(path);
      this.linkEls.push({ el: path, source: l.source.id, target: l.target.id });
      this.nodeToConsumer.set(l.source.id, l.target.id);
      const dependencyIds = this.incomingDependencyIdsByNode.get(l.target.id) ?? [];
      this.incomingDependencyIdsByNode.set(l.target.id, [...dependencyIds, l.source.id]);
    }
    group.appendChild(linkLayer);

    const nodeLayer = document.createElementNS(SVG_NS, 'g');
    for (const n of nodes) {
      const rect = document.createElementNS(SVG_NS, 'rect');
      const centerY = (n.y0 + n.y1) / 2;
      const height = Math.max(MIN_PACKAGE_BOX_HEIGHT, n.y1 - n.y0);
      rect.setAttribute('x', `${n.x0}`);
      rect.setAttribute('y', `${centerY - height / 2}`);
      rect.setAttribute('width', `${n.x1 - n.x0}`);
      rect.setAttribute('height', `${height}`);
      rect.style.setProperty('fill', this.fill(n));
      rect.setAttribute('rx', '1');
      rect.setAttribute('tabindex', '0');
      rect.setAttribute('role', 'img');
      rect.setAttribute('aria-label', this.nodeTooltip(n).replace('\n', ', '));
      rect.appendChild(this.titleEl(this.nodeTooltip(n)));
      for (const show of ['mouseenter', 'focus']) rect.addEventListener(show, () => this.highlight(n));
      for (const hide of ['mouseleave', 'blur']) rect.addEventListener(hide, () => this.clearHighlight());
      nodeLayer.appendChild(rect);
      this.nodeEls.set(n.id, [rect]);

      const text = document.createElementNS(SVG_NS, 'text');
      const leftHalf = n.x0 < width / 2;
      text.setAttribute('x', `${leftHalf ? n.x1 + 5 : n.x0 - 5}`);
      text.setAttribute('y', `${centerY}`);
      text.setAttribute('dy', '0.35em');
      text.setAttribute('text-anchor', leftHalf ? 'start' : 'end');
      text.style.setProperty('fill', 'var(--gr-text-primary)');
      text.setAttribute('font-size', '11');
      text.textContent = `${this.shortName(n.name)} · ${formatBytes(n.subtreeSizeBytes)}`;
      nodeLayer.appendChild(text);
      this.nodeEls.get(n.id)!.push(text);
    }
    group.appendChild(nodeLayer);
  }

  private highlight(n: SankeyNode): void {
    if (!this.graph || this.isPanning || this.highlightedNodeId === n.id) return;
    this.highlightedNodeId = n.id;
    const lit = this.getHoverNodeIds(n.id);
    this.graphRef.nativeElement.classList.add('is-highlighting');
    for (const [id, els] of this.nodeEls) {
      for (const el of els) el.classList.toggle('is-lit', lit.has(id));
    }
    for (const { el, source, target } of this.linkEls) el.classList.toggle('is-lit', lit.has(source) && lit.has(target));
    const consumers = contributesTo(this.graph, n.id).size;
    this.zone.run(() => this.hovered.set({ name: n.name, consumers }));
  }

  private clearHighlight(): void {
    if (this.highlightedNodeId === null) return;
    this.highlightedNodeId = null;
    this.graphRef.nativeElement.classList.remove('is-highlighting');
    this.zone.run(() => this.hovered.set(null));
  }

  private getHoverNodeIds(id: string): Set<string> {
    const lit = new Set([id]);
    for (let consumer = this.nodeToConsumer.get(id); consumer !== undefined; consumer = this.nodeToConsumer.get(consumer)) lit.add(consumer);
    const pending = [id];
    while (pending.length) {
      for (const dependency of this.incomingDependencyIdsByNode.get(pending.pop()!) ?? []) {
        lit.add(dependency);
        pending.push(dependency);
      }
    }
    return lit;
  }

  private fill(n: SankeyNode): string {
    if (n.bucketedCount) return OTHERS_FILL;
    if (n.groupIndex === undefined) return ROOT_FILL;
    return BRANCH_COLORS[n.groupIndex] ?? OTHERS_FILL;
  }

  private nodeTooltip(n: SankeyNode): string {
    if (n.bucketedCount) return `${n.name}\nclosure ${formatBytes(n.subtreeSizeBytes)}`;
    return `${n.name}\nclosure ${formatBytes(n.subtreeSizeBytes)} · own ${formatBytes(n.ownSize)}`;
  }

  private titleEl(text: string): SVGTitleElement {
    const title = document.createElementNS(SVG_NS, 'title');
    title.textContent = text;
    return title;
  }

  onWheel(event: WheelEvent): void {
    event.preventDefault();
    const rect = this.svgRef.nativeElement.getBoundingClientRect();
    const mx = event.clientX - rect.left;
    const my = event.clientY - rect.top;
    this.zoomAt(mx, my, event.deltaY > 0 ? 0.9 : 1.1);
  }

  onSvgPointerDown(event: PointerEvent): void {
    if (event.button !== 0) return;
    this.svgRef.nativeElement.setPointerCapture?.(event.pointerId);
    this.isPanning = true;
    this.clearHighlight();
    this.panStart = { x: event.clientX, y: event.clientY, tx: this.tx(), ty: this.ty() };
  }

  moveClosureDiagramDuringPointerDrag(event: PointerEvent): void {
    if (!this.isPanning) return;
    this.tx.set(this.panStart.tx + event.clientX - this.panStart.x);
    this.ty.set(this.panStart.ty + event.clientY - this.panStart.y);
  }

  endClosureDiagramPointerDrag(): void {
    this.isPanning = false;
  }

  private zoomAt(cx: number, cy: number, factor: number): void {
    const oldScale = this.scale();
    const newScale = Math.max(MIN_SCALE, Math.min(MAX_SCALE, oldScale * factor));
    const eff = newScale / oldScale;
    if (eff === 1) return;
    this.scale.set(newScale);
    this.tx.update((v) => cx - eff * (cx - v));
    this.ty.update((v) => cy - eff * (cy - v));
  }

  zoomIn(): void {
    const rect = this.svgRef?.nativeElement.getBoundingClientRect();
    if (rect) this.zoomAt(rect.width / 2, rect.height / 2, 1.3);
  }

  zoomOut(): void {
    const rect = this.svgRef?.nativeElement.getBoundingClientRect();
    if (rect) this.zoomAt(rect.width / 2, rect.height / 2, 1 / 1.3);
  }

  fitToScreen(): void {
    const rect = this.svgRef?.nativeElement.getBoundingClientRect();
    if (!rect) return;
    const pad = 40;
    const gw = this.bounds.maxX - this.bounds.minX + pad * 2;
    const gh = this.bounds.maxY - this.bounds.minY + pad * 2;
    if (gw <= 0 || gh <= 0) return;
    const fitHeightOnly = rect.width < MIN_DIAGRAM_WIDTH_FOR_HEIGHT_ONLY_FIT;
    const s = Math.min(fitHeightOnly ? Infinity : rect.width / gw, rect.height / gh, 1.2);
    this.zone.run(() => {
      this.scale.set(s);
      this.tx.set(fitHeightOnly ? (pad - this.bounds.minX) * s : rect.width / 2 - ((this.bounds.minX + this.bounds.maxX) / 2) * s);
      this.ty.set(rect.height / 2 - ((this.bounds.minY + this.bounds.maxY) / 2) * s);
    });
  }

  private shortName(name: string): string {
    return name.length > 28 ? name.slice(0, 27) + '…' : name;
  }
}
