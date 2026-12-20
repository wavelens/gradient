/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { ActivatedRoute, ParamMap, convertToParamMap, provideRouter } from '@angular/router';
import { BehaviorSubject, Observable, Subject, map, of, throwError } from 'rxjs';
import { EvaluationsService } from '@core/services/evaluations.service';
import { LiveEvent, LiveService } from '@core/services/live.service';
import { DependencyTreeComponent } from './dependency-tree.component';
import { BuildGraph, DependencyEdge, GraphDirection } from '@core/models';

const node = (id: string, status: string | null) => ({
  id, build: status == null ? null : id, name: id, path: `/nix/store/hash-${id}.drv`, status,
  build_time_ms: null, build_started_at: null,
});

type ShownEdge = Omit<DependencyEdge, 'kind'> & Partial<DependencyEdge>;
type Shown = Omit<BuildGraph, 'truncated' | 'truncated_node_ids' | 'edges'> &
  Partial<Omit<BuildGraph, 'edges'>> & { edges: ShownEdge[] };

const withKinds = (graph: Shown): BuildGraph => ({
  truncated: false,
  truncated_node_ids: [],
  ...graph,
  edges: graph.edges.map((edge) => ({ kind: 'build_time', ...edge })),
});

interface SetupOptions {
  dependents?: Shown;
  firstLoad?: Observable<Shown>;
  graphsByBuildAndDirection?: Record<string, Observable<Shown>>;
}

describe('DependencyTreeComponent', () => {
  afterEach(() => vi.useRealTimers());

  function setup(dependencies: Shown, options: SetupOptions = {}) {
    vi.useFakeTimers();
    const frames = new Subject<LiveEvent>();
    const params = new BehaviorSubject<ParamMap>(convertToParamMap({ project: 'proj', buildId: 'b1' }));
    const graphs: Record<GraphDirection, BuildGraph> = {
      build_dependencies: withKinds(dependencies),
      same_evaluation_dependents: withKinds({ root: dependencies.root, nodes: [dependencies.nodes[0]], edges: [], ...options.dependents }),
    };
    const getBuildGraph = vi.fn((id: string, direction: GraphDirection) =>
      options.graphsByBuildAndDirection?.[`${id}:${direction}`]?.pipe(map(withKinds)) ?? of(graphs[direction]));
    if (options.firstLoad) getBuildGraph.mockReturnValueOnce(options.firstLoad.pipe(map(withKinds)));
    TestBed.configureTestingModule({
      imports: [DependencyTreeComponent],
      providers: [
        provideRouter([]),
        { provide: BreadcrumbsService, useValue: { buildPage: () => [] } },
        { provide: ActivatedRoute, useValue: {
          paramMap: params,
          snapshot: { queryParamMap: convertToParamMap({ eval: 'e1' }) },
        } },
        { provide: EvaluationsService, useValue: { getBuildGraph, getBuild: () => of({ id: 'b1', evaluation: 'e9' }) } },
        { provide: LiveService, useValue: { connect: () => frames } },
      ],
    });
    const fixture = TestBed.createComponent(DependencyTreeComponent);
    fixture.detectChanges();
    const el = fixture.nativeElement as HTMLElement;
    const columns = () => [...el.querySelectorAll<HTMLElement>('.tree-columns .build-column')];
    const names = (column: HTMLElement) => [...column.querySelectorAll('.build-name')].map((name) => name.textContent?.trim());
    const rowNamed = (name: string) =>
      [...el.querySelectorAll<HTMLButtonElement>('button.build-row')].find((row) => row.querySelector('.build-name')?.textContent?.trim() === name)!;
    const current = () => el.querySelector('.build-row[aria-current="true"] .build-name')?.textContent?.trim();
    const click = (name: string) => {
      rowNamed(name).click();
      fixture.detectChanges();
    };
    const send = (event: string, content: Record<string, unknown> = {}) => {
      frames.next({ event, at: '', content });
      vi.advanceTimersByTime(300);
      fixture.detectChanges();
    };
    return { fixture, el, columns, names, current, click, params, getBuildGraph, send };
  }

  it('shows the build, its direct dependencies and its dependents', () => {
    const { el, columns, names, fixture } = setup(
      { root: 'b1', nodes: [node('b1', 'Building'), node('lib', 'Completed'), node('libc', 'Completed')], edges: [{ source: 'lib', target: 'b1' }, { source: 'libc', target: 'lib' }] },
      { dependents: { root: 'b1', nodes: [node('b1', 'Building'), node('app', 'Queued')], edges: [{ source: 'b1', target: 'app' }] } },
    );

    expect(columns().map(names)).toEqual([['b1'], ['lib']]);
    expect(el.querySelector('.header-name')?.textContent).toContain('b1');
    expect(el.querySelector('.info-name')?.textContent).toBe('hash-b1');
    const dependents = el.querySelector('.info-dependents')!;
    expect(dependents.textContent).toContain('Dependents (1):');
    expect(dependents.querySelector('a')?.getAttribute('href')).toBe('/project/proj/dependency-tree/app?eval=e1');
    fixture.destroy();
  });

  it('opens the next column on click and fetches the dependents of the selected build once the selection rests', () => {
    const { el, columns, names, click, getBuildGraph, fixture } = setup(
      { root: 'b1', nodes: [node('b1', 'Completed'), node('lib', 'Completed'), node('libc', 'Completed')], edges: [{ source: 'lib', target: 'b1' }, { source: 'libc', target: 'lib' }] },
      { graphsByBuildAndDirection: {
        'libc:same_evaluation_dependents': of({ truncated: false, truncated_node_ids: [], root: 'libc', nodes: [node('libc', 'Completed'), node('lib', 'Completed')], edges: [{ source: 'libc', target: 'lib' }] }),
      } },
    );

    click('lib');
    expect(columns().map(names)).toEqual([['b1'], ['lib'], ['libc']]);
    click('libc');
    expect(columns().map(names)).toEqual([['lib'], ['libc'], []]);
    expect(el.querySelector('.info-name')?.textContent).toBe('hash-libc');
    expect(el.querySelector('.info-dependents gr-skeleton')).not.toBeNull();

    vi.advanceTimersByTime(150);
    fixture.detectChanges();
    expect(getBuildGraph).toHaveBeenCalledTimes(3);
    expect(getBuildGraph).toHaveBeenLastCalledWith('libc', 'same_evaluation_dependents', 1);
    expect(el.querySelector('.info-dependents')?.textContent).toContain('lib');
    fixture.destroy();
  });

  it('puts failed builds first', () => {
    const { columns, names, fixture } = setup({
      root: 'b1',
      nodes: [node('b1', 'DependencyFailed'), node('a-cached', 'Substituted'), node('b-cached', 'Substituted'), node('z-broken', 'FailedPermanent')],
      edges: ['a-cached', 'b-cached', 'z-broken'].map((source) => ({ source, target: 'b1' })),
    });

    expect(names(columns()[1])).toEqual(['z-broken', 'a-cached', 'b-cached']);
    fixture.destroy();
  });

  it('lists runtime dependencies, then build-time dependencies, then sources under headings', () => {
    const { columns, names, fixture } = setup({
      root: 'b1',
      nodes: [node('b1', 'Queued'), node('src', 'Completed'), node('gcc', 'FailedPermanent'), node('glibc', 'Completed'), node('cmake', 'Completed')],
      edges: [
        { source: 'src', target: 'b1', kind: 'source' },
        { source: 'gcc', target: 'b1', kind: 'build_time' },
        { source: 'glibc', target: 'b1', kind: 'runtime' },
        { source: 'cmake', target: 'b1', kind: 'build_time' },
      ],
    });

    const column = columns()[1];
    expect(names(column)).toEqual(['glibc', 'gcc', 'cmake', 'src']);
    expect([...column.querySelectorAll('.column-group')].map((heading) => heading.textContent?.trim())).toEqual(['Runtime', 'Build time', 'Sources']);
    fixture.destroy();
  });

  it('moves the selection with the arrow keys', () => {
    const { el, current, fixture } = setup({
      root: 'b1',
      nodes: [node('b1', 'DependencyFailed'), node('a', 'FailedPermanent'), node('b', 'Completed'), node('c', 'Completed')],
      edges: [{ source: 'a', target: 'b1' }, { source: 'b', target: 'b1' }, { source: 'c', target: 'a' }],
    });
    document.body.appendChild(el);
    const press = (key: string) => {
      el.querySelector('.tree-columns')!.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true }));
      fixture.detectChanges();
    };

    press('ArrowRight');
    expect(current()).toBe('a');
    press('ArrowDown');
    expect(current()).toBe('b');
    press('ArrowUp');
    press('ArrowRight');
    expect(current()).toBe('c');
    expect(document.activeElement?.querySelector('.build-name')?.textContent?.trim()).toBe('c');
    press('ArrowLeft');
    expect(current()).toBe('a');
    fixture.destroy();
    el.remove();
  });

  const truncatedChain: Shown = {
    root: 'b1',
    truncated: true,
    truncated_node_ids: ['l2'],
    nodes: [node('b1', 'Building'), node('l1', 'Completed'), node('l2', 'Completed'), node('l3', 'Completed')],
    edges: [{ source: 'l1', target: 'b1' }, { source: 'l2', target: 'l1' }, { source: 'l3', target: 'l2' }],
  };
  const l2Dependencies: Shown = {
    truncated: false,
    truncated_node_ids: [],
    root: 'l2',
    nodes: [node('l2', 'Completed'), node('l3', 'Completed'), node('l4', 'Completed')],
    edges: [{ source: 'l3', target: 'l2' }, { source: 'l4', target: 'l2' }],
  };

  it('fetches the dependencies of a build whose list the server cut short', () => {
    const deeper = new Subject<Shown>();
    const { el, columns, names, click, getBuildGraph, fixture } = setup(truncatedChain, { graphsByBuildAndDirection: { 'l2:build_dependencies': deeper } });

    click('l1');
    vi.advanceTimersByTime(150);
    expect(getBuildGraph).not.toHaveBeenCalledWith('l1', 'build_dependencies');
    click('l2');
    expect(names(columns()[2])).toEqual(['l3']);
    expect(columns()[2].querySelector('gr-skeleton')).not.toBeNull();
    vi.advanceTimersByTime(150);
    expect(getBuildGraph).toHaveBeenCalledWith('l2', 'build_dependencies');

    deeper.next(l2Dependencies);
    fixture.detectChanges();
    expect(names(columns()[2])).toEqual(['l3', 'l4']);
    expect(el.querySelector('.tree-columns gr-skeleton')).toBeNull();
    fixture.destroy();
  });

  it('applies live status changes to separately loaded builds without fetching their graphs again', () => {
    const { el, click, getBuildGraph, send, fixture } = setup(truncatedChain, { graphsByBuildAndDirection: { 'l2:build_dependencies': of(l2Dependencies) } });

    click('l1');
    click('l2');
    vi.advanceTimersByTime(150);
    getBuildGraph.mockClear();
    send('build.status_changed', { build_id: 'l4', status: 4 });
    expect(getBuildGraph.mock.calls.map(([id, direction]) => `${id}:${direction}`).sort())
      .toEqual(['b1:build_dependencies', 'b1:same_evaluation_dependents']);
    expect(el.querySelector('gr-status-icon[aria-label="Failed"]')?.closest('.build-row')?.querySelector('.build-name')?.textContent).toBe('l4');
    fixture.destroy();
  });

  it('says when the details of a build fail to load and loads them again on Retry', () => {
    const failures: Record<string, Observable<Shown>> = { 'lib:same_evaluation_dependents': throwError(() => new Error('offline')) };
    const { el, click, getBuildGraph, fixture } = setup(
      { root: 'b1', nodes: [node('b1', 'Completed'), node('lib', 'Completed')], edges: [{ source: 'lib', target: 'b1' }] },
      { graphsByBuildAndDirection: failures },
    );

    click('lib');
    vi.advanceTimersByTime(150);
    fixture.detectChanges();
    const info = el.querySelector('.info-dependents')!;
    expect(info.textContent).toContain("Couldn't load this build's details.");
    expect(el.querySelector('.tree-columns')?.textContent).toContain('No dependencies');
    expect(info.querySelector('gr-skeleton')).toBeNull();

    delete failures['lib:same_evaluation_dependents'];
    info.querySelector<HTMLButtonElement>('button')!.click();
    vi.advanceTimersByTime(150);
    fixture.detectChanges();
    expect(getBuildGraph).toHaveBeenLastCalledWith('lib', 'same_evaluation_dependents', 1);
    expect(el.querySelector('.info-dependents')?.textContent).toContain('Dependents:');
    fixture.destroy();
  });

  it('marks a dependents list the server cut short', () => {
    const { el, fixture } = setup(
      { root: 'b1', nodes: [node('b1', 'Completed')], edges: [] },
      { dependents: { root: 'b1', truncated: true, truncated_node_ids: ['b1'], nodes: [node('b1', 'Completed'), node('app', 'Queued')], edges: [{ source: 'b1', target: 'app' }] } },
    );

    expect(el.querySelector('.info-label')?.textContent).toBe('Dependents (1+):');
    fixture.destroy();
  });

  it('leaves the selection alone when arrow keys are pressed in the search results', () => {
    const { el, current, fixture } = setup({
      root: 'b1',
      nodes: [node('b1', 'Completed'), node('lib', 'Completed')],
      edges: [{ source: 'lib', target: 'b1' }],
    });
    fixture.componentInstance.buildSearchText.set('lib');
    fixture.detectChanges();

    el.querySelector('.tree-columns')!.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true }));
    fixture.componentInstance.buildSearchText.set('');
    fixture.detectChanges();
    expect(current()).toBe('b1');
    fixture.destroy();
  });

  it('searches every loaded build and jumps to the picked one', () => {
    const { el, columns, names, fixture } = setup({
      root: 'b1',
      nodes: [node('b1', 'Queued'), node('lib', 'Completed'), node('openssl', 'Building')],
      edges: [{ source: 'lib', target: 'b1' }, { source: 'openssl', target: 'lib' }],
    });
    const cmp = fixture.componentInstance;

    cmp.buildSearchText.set('ssl');
    fixture.detectChanges();
    const results = el.querySelector('.search-results')!;
    expect(names(results as HTMLElement)).toEqual(['openssl']);

    results.querySelector<HTMLButtonElement>('button')!.click();
    fixture.detectChanges();
    expect(cmp.buildSearchText()).toBe('');
    expect(columns().map(names)).toEqual([['lib'], ['openssl'], []]);
    expect(el.querySelector('.info-name')?.textContent).toBe('hash-openssl');
    fixture.destroy();
  });

  it('hides built dependencies on request', () => {
    const { columns, fixture } = setup({
      root: 'b1',
      nodes: [node('b1', 'Queued'), node('lib', 'Completed')],
      edges: [{ source: 'lib', target: 'b1' }],
    });

    fixture.componentInstance.unfinishedOnly.set(true);
    fixture.detectChanges();
    expect(columns()[1].textContent?.trim()).toBe('Everything built');
    fixture.destroy();
  });

  it('links the selected build to its log', () => {
    const { el, click, fixture } = setup({ root: 'b1', nodes: [node('b1', 'Completed'), node('lib', 'Completed')], edges: [{ source: 'lib', target: 'b1' }] });
    const logHref = () => [...el.querySelectorAll('a')].find((a) => a.textContent?.includes('Open log'))?.getAttribute('href');

    expect(logHref()).toBe('/project/proj/log/e9?build=b1');
    click('lib');
    expect(logHref()).toBe('/project/proj/log/e9?build=lib');
    fixture.destroy();
  });

  it('moves focus to the search with Ctrl+F and leaves a second Ctrl+F to the browser', () => {
    const { el, fixture } = setup({ root: 'b1', nodes: [node('b1', 'Completed')], edges: [] });
    document.body.appendChild(el);
    const press = () => {
      const find = new KeyboardEvent('keydown', { key: 'f', ctrlKey: true, cancelable: true, bubbles: true });
      document.body.dispatchEvent(find);
      return find.defaultPrevented;
    };

    expect(press()).toBe(true);
    expect(document.activeElement).toBe(el.querySelector('input[type=search]'));
    expect(press()).toBe(false);
    fixture.destroy();
    el.remove();
  });

  it('loads the new build when the route moves to another build', () => {
    const { params, getBuildGraph, fixture } = setup({ root: 'b1', nodes: [node('b1', 'Completed')], edges: [] });

    params.next(convertToParamMap({ project: 'proj', buildId: 'lib' }));
    expect(getBuildGraph).toHaveBeenLastCalledWith('lib', 'same_evaluation_dependents', 1);
    expect(getBuildGraph).toHaveBeenCalledWith('lib', 'build_dependencies');
    fixture.destroy();
  });

  it('reloads both directions on a status change but not on transfer progress', () => {
    const { getBuildGraph, send, fixture } = setup({ root: 'b1', nodes: [node('b1', 'Building')], edges: [] });

    expect(getBuildGraph).toHaveBeenCalledTimes(2);
    send('build.progress');
    expect(getBuildGraph).toHaveBeenCalledTimes(2);
    send('build.status_changed');
    expect(getBuildGraph).toHaveBeenCalledTimes(4);
    fixture.destroy();
  });

  it('does not follow live updates once nothing is left to build', () => {
    const { getBuildGraph, send, el, fixture } = setup({
      root: 'b1',
      nodes: [node('b1', 'Completed'), node('input', null)],
      edges: [{ source: 'input', target: 'b1' }],
    });

    send('build.status_changed');
    expect(getBuildGraph).toHaveBeenCalledTimes(2);
    expect(el.querySelector('[aria-label="No build"]')).not.toBeNull();
    fixture.destroy();
  });

  it('shows skeletons in the page layout until the first load arrives', () => {
    const pending = new Subject<Shown>();
    const loaded = { root: 'b1', nodes: [node('b1', 'Completed'), node('lib', 'Completed')], edges: [{ source: 'lib', target: 'b1' }] };
    const { el, columns, names, fixture } = setup(loaded, { firstLoad: pending });

    expect(el.querySelector('gr-breadcrumb')).not.toBeNull();
    expect(el.querySelector('.header-name gr-skeleton')).not.toBeNull();
    expect(el.querySelectorAll('.tree-columns .build-row gr-skeleton').length).toBeGreaterThan(0);
    expect(el.querySelector('.selection-info gr-skeleton')).not.toBeNull();

    pending.next({ truncated: false, truncated_node_ids: [], ...loaded });
    pending.complete();
    fixture.detectChanges();
    expect(el.querySelector('gr-skeleton')).toBeNull();
    expect(columns().map(names)).toEqual([['b1'], ['lib']]);
    fixture.destroy();
  });

  it('keeps the breadcrumb on a failed load and loads again on Try Again', () => {
    const { el, getBuildGraph, fixture } = setup(
      { root: 'b1', nodes: [node('b1', 'Completed')], edges: [] },
      { firstLoad: throwError(() => ({ status: 500, message: 'database unavailable' })) },
    );
    expect(el.querySelector('gr-breadcrumb')).not.toBeNull();
    expect(el.textContent).toContain('database unavailable');

    [...el.querySelectorAll('button')].find((b) => b.textContent?.includes('Try Again'))!.click();
    fixture.detectChanges();
    expect(getBuildGraph).toHaveBeenCalledTimes(4);
    expect(el.querySelector('.tree-columns')?.textContent).toContain('No dependencies');
    fixture.destroy();
  });
});
