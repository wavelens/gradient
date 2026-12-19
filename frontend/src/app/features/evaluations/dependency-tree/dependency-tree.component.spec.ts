/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { ActivatedRoute, ParamMap, convertToParamMap, provideRouter } from '@angular/router';
import { BehaviorSubject, Observable, Subject, of, throwError } from 'rxjs';
import { EvaluationsService } from '@core/services/evaluations.service';
import { LiveEvent, LiveService } from '@core/services/live.service';
import { DependencyTreeComponent } from './dependency-tree.component';
import { BuildGraph, GraphDirection } from '@core/models';

const node = (id: string, status: string | null) => ({
  id, build: status == null ? null : id, name: id, path: `/nix/store/hash-${id}.drv`, status,
  build_time_ms: null, build_started_at: null,
});

type Shown = Omit<BuildGraph, 'truncated'> & Partial<BuildGraph>;

describe('DependencyTreeComponent', () => {
  afterEach(() => vi.useRealTimers());

  function setup(dependencies: Shown, dependents: Shown = { root: dependencies.root, nodes: [dependencies.nodes[0]], edges: [] }, firstLoad?: Observable<BuildGraph>) {
    vi.useFakeTimers();
    const frames = new Subject<LiveEvent>();
    const params = new BehaviorSubject<ParamMap>(convertToParamMap({ project: 'proj', buildId: 'b1' }));
    const graphs: Record<GraphDirection, BuildGraph> = {
      build_dependencies: { truncated: false, ...dependencies },
      same_evaluation_dependents: { truncated: false, ...dependents },
    };
    const getBuildGraph = vi.fn((_: string, direction: GraphDirection) => of(graphs[direction]));
    if (firstLoad) getBuildGraph.mockReturnValueOnce(firstLoad);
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
    const column = (side: string) => el.querySelector<HTMLElement>(`.side-column--${side}`)!;
    const send = (event: string) => {
      frames.next({ event, at: '', content: {} });
      vi.advanceTimersByTime(300);
      fixture.detectChanges();
    };
    return { fixture, el, column, params, getBuildGraph, send };
  }

  it('lists dependencies on the left and dependents on the right', () => {
    const { el, column, fixture } = setup(
      { root: 'b1', nodes: [node('b1', 'Building'), node('lib', 'Completed'), node('libc', 'Completed')], edges: [{ source: 'lib', target: 'b1' }, { source: 'libc', target: 'lib' }] },
      { root: 'b1', nodes: [node('b1', 'Building'), node('app', 'Queued')], edges: [{ source: 'b1', target: 'app' }] },
    );

    expect(column('dependencies').querySelector('.column-count')?.textContent?.trim()).toBe('1');
    expect(column('dependencies').textContent).toContain('2 in total');
    expect(column('dependencies').textContent).toContain('lib');
    expect(column('dependencies').textContent).not.toContain('libc');
    expect(column('dependents').textContent).toContain('app');
    expect(el.querySelector('.header-name')?.textContent).toContain('b1');
    fixture.destroy();
  });

  it('puts failed builds first and folds cached builds into one row that opens on click', () => {
    const { column, fixture } = setup({
      root: 'b1',
      nodes: [node('b1', 'DependencyFailed'), node('a-cached', 'Substituted'), node('b-cached', 'Substituted'), node('z-broken', 'FailedPermanent')],
      edges: ['a-cached', 'b-cached', 'z-broken'].map((source) => ({ source, target: 'b1' })),
    });
    const rows = () => [...column('dependencies').querySelectorAll<HTMLElement>('.build-row')];

    expect(rows().map((row) => row.querySelector('.build-name, .group-label')?.textContent)).toEqual(['z-broken', 'From cache']);
    expect(rows()[0].getAttribute('aria-label')).toBe('z-broken, Failed');
    const group = rows()[1] as HTMLButtonElement;
    expect(group.getAttribute('aria-expanded')).toBe('false');
    group.click();
    fixture.detectChanges();
    expect(rows().map((row) => row.querySelector('.build-name, .group-label')?.textContent)).toEqual(['z-broken', 'From cache', 'a-cached', 'b-cached']);
    fixture.destroy();
  });

  it('searches the whole closure and hides built builds on request', () => {
    const { el, column, fixture } = setup({
      root: 'b1',
      nodes: [node('b1', 'Queued'), node('lib', 'Completed'), node('openssl', 'Building')],
      edges: [{ source: 'lib', target: 'b1' }, { source: 'openssl', target: 'lib' }],
    });
    const cmp = fixture.componentInstance;

    cmp.buildSearchText.set('ssl');
    fixture.detectChanges();
    expect(column('dependencies').textContent).toContain('openssl');
    expect(column('dependencies').textContent).not.toContain('lib ');

    cmp.buildSearchText.set('');
    cmp.unfinishedOnly.set(true);
    fixture.detectChanges();
    expect(column('dependencies').textContent).toContain('Every build in this column completed.');
    expect(el.textContent).toContain('1 building');
    fixture.destroy();
  });

  it('links each build row to its own tree and the focused build to its log', () => {
    const { column, el, fixture } = setup({ root: 'b1', nodes: [node('b1', 'Completed'), node('lib', 'Completed')], edges: [{ source: 'lib', target: 'b1' }] });

    expect(column('dependencies').querySelector('a.build-row')?.getAttribute('href')).toBe('/project/proj/dependency-tree/lib?eval=e1');
    expect([...el.querySelectorAll('a')].find((a) => a.textContent?.includes('Open log'))?.getAttribute('href')).toBe('/project/proj/log/e9?build=b1');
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
    expect(getBuildGraph).toHaveBeenLastCalledWith('lib', 'same_evaluation_dependents');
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
    expect(el.textContent).toContain('No build');
    fixture.destroy();
  });

  it('shows skeletons in the page layout until the first load arrives', () => {
    const pending = new Subject<BuildGraph>();
    const { el, column, fixture } = setup({ root: 'b1', nodes: [node('b1', 'Completed'), node('lib', 'Completed')], edges: [{ source: 'lib', target: 'b1' }] }, undefined, pending);

    expect(el.querySelector('gr-breadcrumb')).not.toBeNull();
    expect(el.querySelector('.header-name gr-skeleton')).not.toBeNull();
    expect(column('dependencies').querySelectorAll('.build-row gr-skeleton').length).toBeGreaterThan(0);
    expect(column('dependencies').querySelector('.column-count')).toBeNull();
    expect(el.querySelector('.focus-card gr-skeleton')).not.toBeNull();
    expect(el.querySelector('.tree-columns.is-loading')).toBeNull();

    pending.next({ truncated: false, root: 'b1', nodes: [node('b1', 'Completed'), node('lib', 'Completed')], edges: [{ source: 'lib', target: 'b1' }] });
    pending.complete();
    fixture.detectChanges();
    expect(el.querySelector('gr-skeleton')).toBeNull();
    expect(column('dependencies').textContent).toContain('lib');
    fixture.destroy();
  });

  it('keeps the breadcrumb on a failed load and loads again on Try Again', () => {
    const { el, getBuildGraph, fixture } = setup(
      { root: 'b1', nodes: [node('b1', 'Completed')], edges: [] }, undefined,
      throwError(() => ({ status: 500, message: 'database unavailable' })),
    );
    expect(el.querySelector('gr-breadcrumb')).not.toBeNull();
    expect(el.textContent).toContain('database unavailable');

    [...el.querySelectorAll('button')].find((b) => b.textContent?.includes('Try Again'))!.click();
    fixture.detectChanges();
    expect(getBuildGraph).toHaveBeenCalledTimes(4);
    expect(el.querySelector('.side-column--dependencies')?.textContent).toContain('This build has no dependencies.');
    fixture.destroy();
  });
});
