/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { ActivatedRoute, Router, convertToParamMap, provideRouter } from '@angular/router';
import { BehaviorSubject, NEVER, Observable, Subject, of, throwError } from 'rxjs';
import { DashboardTaskTableComponent } from './dashboard-task-table.component';
import { DashboardService } from '@core/services/dashboard.service';
import { BuildStatusCounts, TaskRow, TasksPage } from '@core/models';

const builds = (counts: Partial<BuildStatusCounts>): BuildStatusCounts => ({
  completed: 0, failed: 0, building: 0, queued: 0, substituted: 0, aborted: 0, dependency_failed: 0, ...counts,
});

const row = (task: string): TaskRow => ({
  project: 'infra',
  project_display_name: 'Infrastructure',
  task,
  task_display_name: `${task} build`,
  starred: false,
  active: true,
  tier: 'active',
  latest: { id: 'e1', status: 'Failed', commit: 'a1b2c3d4', created_at: '2026-09-23T10:00:00' },
  latest_evaluation_build_counts: builds({ completed: 41, failed: 4 }),
  delta: 3,
  speed_ms: 840_000,
  history: [],
});

const PAGE: TasksPage = {
  filter: 'all',
  counts: { all: 12, failing: 3, starred: 0 },
  total: 12,
  tasks: [row('hosts')],
};
const STARRED: TasksPage = { ...PAGE, filter: 'starred', counts: { all: 12, failing: 3, starred: 2 } };
const chipLabels = (root: HTMLElement) =>
  Array.from(root.querySelectorAll('gr-tab-switch button')).map((c) => c.textContent?.replace(/\s+/g, ' ').trim());

function render(filter: string | null, page: () => Observable<TasksPage>, extraQueryParams: Record<string, string> = {}) {
  const tasks = vi.fn(page);
  const params = new BehaviorSubject(convertToParamMap({ ...(filter ? { filter } : {}), ...extraQueryParams }));
  TestBed.configureTestingModule({
    imports: [DashboardTaskTableComponent],
    providers: [
      provideRouter([]),
      { provide: DashboardService, useValue: { tasks } },
      { provide: ActivatedRoute, useValue: { queryParamMap: params } },
    ],
  });
  const f = TestBed.createComponent(DashboardTaskTableComponent);
  f.detectChanges();
  return { f, tasks, params, root: f.nativeElement as HTMLElement };
}

async function settle(f: ComponentFixture<unknown>) {
  f.detectChanges();
  await f.whenStable();
  f.detectChanges();
}

describe('DashboardTaskTableComponent', () => {
  afterEach(() => vi.restoreAllMocks());

  it('reads the chip from the url and shows every count', async () => {
    const { f, tasks, root } = render('failing', () => of(PAGE));
    await settle(f);
    expect(tasks).toHaveBeenCalledWith('failing', 1, 10, 60);
    expect(chipLabels(root)).toEqual(['All 12', 'Failing 3']);
    expect(root.querySelector('gr-tab-switch button.is-selected')?.textContent).toContain('Failing');
  });

  it('Make the waiting reason visible for the latest evaluation of a waiting task.', async () => {
    const waiting = row('hosts');
    waiting.latest = { ...waiting.latest!, status: 'Waiting', waiting_reason: { kind: 'no_cache' } };
    const { f, root } = render(null, () => of({ ...PAGE, tasks: [waiting] }));
    await settle(f);
    expect(root.querySelector('.meta .waiting')?.textContent).toContain('No writable cache');
    expect(root.querySelector('.meta code')).toBeNull();
    expect(root.querySelector('.cells')?.textContent).not.toContain('No writable cache');
  });

  it('explains a building evaluation that waits for exec jobs in the icon label and meta line', async () => {
    const building = row('hosts');
    building.latest = { ...building.latest!, status: 'Building', waiting_reason: { kind: 'exec_jobs', waiting_exec_jobs: 1 } };
    const { f, root } = render(null, () => of({ ...PAGE, tasks: [building] }));
    await settle(f);
    const reason = root.querySelector('.meta .waiting')?.textContent?.trim() ?? '';
    expect(reason).not.toBe('');
    expect(root.querySelector('gr-status-icon')?.getAttribute('aria-label')).toBe(reason);
    expect(root.querySelector('gr-status-icon')?.getAttribute('data-phase')).toBe('waiting');
  });

  it('names failed builds next to the built count in danger text and on the phone meta line', async () => {
    const { f, root } = render(null, () => of(PAGE));
    await settle(f);
    const passed = root.querySelector('gr-row .value')!;
    expect(passed.querySelector('b')?.textContent).toBe('41 of 45');
    expect(passed.querySelector('b')?.classList).not.toContain('failing');
    expect(passed.querySelector('small.tally-failed')?.textContent).toBe('4 failed');
    expect(root.querySelector('.meta .passed-on-phone')?.textContent?.replace(/\s+/g, ' ').trim()).toBe('41 of 45 4 failed');
    expect(root.querySelector('.meta .passed-on-phone .tally-failed')?.textContent).toBe('4 failed');
    expect(root.querySelector('.meta code')?.getAttribute('title')).toBe('a1b2c3d4');
  });

  it('leaves the passed count and average time empty for a waiting evaluation', async () => {
    const waiting = row('hosts');
    waiting.latest = { ...waiting.latest!, status: 'Waiting' };
    const { f, root } = render(null, () => of({ ...PAGE, tasks: [{ ...waiting, latest_evaluation_build_counts: builds({}) }] }));
    await settle(f);
    const values = Array.from(root.querySelectorAll('gr-row .value')).map((c) => c.textContent?.trim());
    expect(values).toEqual(['', '']);
    expect(root.querySelector('.meta .passed-on-phone')).toBeNull();
  });

  it('names an evaluation error in place of the passed count and average time', async () => {
    const evaluationError = { ...row('hosts'), latest_evaluation_build_counts: builds({}), delta: 0 };
    const { f, root } = render(null, () => of({ ...PAGE, tasks: [evaluationError] }));
    await settle(f);
    const values = Array.from(root.querySelectorAll('gr-row .value')).map((c) => c.textContent?.trim());
    expect(values).toEqual(['Eval error', '']);
  });

  it('shows only the status for an aborted newest evaluation, not its partial ratio and time', async () => {
    const aborted = { ...row('hosts'), latest_evaluation_build_counts: builds({ completed: 1, queued: 2 }) };
    aborted.latest = { ...aborted.latest!, status: 'Aborted' };
    const { f, root } = render(null, () => of({ ...PAGE, tasks: [aborted] }));
    await settle(f);
    const values = Array.from(root.querySelectorAll('gr-row .value')).map((c) => c.textContent?.trim());
    expect(values).toEqual(['Aborted', '']);
  });

  it('marks a deactivated task without evaluations as disabled', async () => {
    const deactivated = { ...row('hosts'), active: false, latest: null, latest_evaluation_build_counts: null };
    const { f, root } = render(null, () => of({ ...PAGE, tasks: [deactivated] }));
    await settle(f);
    expect(root.querySelector('gr-row .meta')?.textContent?.trim()).toBe('Inactive');
  });

  it('puts a neutral icon in the status slot of a task that never ran', async () => {
    const neverRun = { ...row('hosts'), latest: null, latest_evaluation_build_counts: null };
    const { f, root } = render(null, () => of({ ...PAGE, tasks: [neverRun, row('docs')] }));
    await settle(f);
    const [first, second] = Array.from(root.querySelectorAll('gr-row'));
    expect(first.querySelector('gr-status-icon')).toBeNull();
    expect(first.querySelector('gr-icon.never-run [role="img"]')?.getAttribute('aria-label')).toBe('Never run');
    expect(first.querySelector('.meta')?.textContent).toContain('No evaluations yet');
    expect(second.querySelector('gr-status-icon')).not.toBeNull();
    expect(second.querySelector('gr-icon.never-run')).toBeNull();
  });

  it('leaves the filter to the server when the url has no filter and puts Starred first for a user with starred tasks', async () => {
    const { f, tasks, root } = render(null, () => of(STARRED));
    await settle(f);
    expect(tasks).toHaveBeenCalledWith(null, 1, 10, 60);
    expect(chipLabels(root)).toEqual(['Starred 2', 'All 12', 'Failing 3']);
    expect(root.querySelector('gr-tab-switch button.is-selected')?.textContent).toContain('Starred');
  });

  it('drops a starred filter from the url when nothing is starred', async () => {
    const navigate = vi.spyOn(Router.prototype, 'navigate').mockResolvedValue(true);
    const { f } = render('starred', () => of({ ...PAGE, filter: 'starred', total: 0, tasks: [] }));
    await settle(f);
    expect(navigate).toHaveBeenCalledWith([], expect.objectContaining({ queryParams: { filter: null }, replaceUrl: true }));
  });

  it('writes the chip into the url and leaves loading to the url', () => {
    const { tasks, root } = render(null, () => of(PAGE));
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigate').mockResolvedValue(true);
    (root.querySelectorAll('gr-tab-switch button')[0] as HTMLElement).click();
    expect(navigate).toHaveBeenCalledWith([], expect.objectContaining({ queryParams: { filter: 'all', page: null } }));
    expect(tasks).toHaveBeenCalledTimes(1);
  });

  it('reloads when the filter in the url changes', async () => {
    const { f, tasks, params, root } = render(null, () => of(STARRED));
    params.next(convertToParamMap({ filter: 'starred' }));
    await settle(f);
    expect(tasks).toHaveBeenLastCalledWith('starred', 1, 10, 60);
    expect(root.querySelector('gr-tab-switch button.is-selected')?.textContent).toContain('Starred');
    params.next(convertToParamMap({ filter: 'starred', other: 'x' }));
    expect(tasks).toHaveBeenCalledTimes(2);
  });

  it('drops a response that a newer filter overtook', () => {
    const responses = [new Subject<TasksPage>(), new Subject<TasksPage>()];
    let call = 0;
    const { f, params, root } = render(null, () => responses[call++]);
    params.next(convertToParamMap({ filter: 'failing' }));
    responses[0].next({ ...PAGE, tasks: [row('stale')] });
    responses[1].next({ ...PAGE, tasks: [row('fresh')] });
    f.detectChanges();
    expect(root.querySelector('gr-row-list')?.textContent).toContain('fresh');
    expect(root.querySelector('gr-row-list')?.textContent).not.toContain('stale');
  });

  it('drops a background reload that a filter change overtook', () => {
    const background = new Subject<TasksPage>();
    let call = 0;
    const { f, params, root } = render(null, () => (++call === 2 ? background : of({ ...PAGE, tasks: [row(`load${call}`)] })));
    f.componentInstance.reloadSilentlyKeepingContentOnError().subscribe();
    params.next(convertToParamMap({ filter: 'failing' }));
    background.next({ ...PAGE, tasks: [row('stale')] });
    f.detectChanges();
    expect(root.querySelector('gr-row-list')?.textContent).toContain('load3');
    expect(root.querySelector('gr-row-list')?.textContent).not.toContain('stale');
  });

  it('passed and duration labels appear once in header row', () => {
    const { root } = render(null, () => of(PAGE));
    const header = Array.from(root.querySelectorAll('.columns span')).map((s) => s.textContent?.trim());
    expect(header).toEqual(['', 'builds', 'average time']);
    const values = Array.from(root.querySelectorAll('gr-row .value')).map((c) => [
      c.querySelector('b')?.textContent?.trim(),
      c.querySelector('small.sr-only')?.textContent?.trim(),
    ]);
    expect(values).toEqual([['41 of 45', 'builds built'], ['14m 00s', 'average time']]);
  });

  it('names the project and task by display name and shows slugs only in the hover title', () => {
    const row = render(null, () => of(PAGE)).root.querySelector<HTMLElement>('gr-row')!;
    expect(row.querySelector<HTMLElement>('.name')!.title).toBe('Infrastructure / hosts build (infra/hosts)');
    expect(row.querySelector('.name')!.textContent).not.toContain('infra ');
    expect(row.querySelector('a.row-link')!.getAttribute('href')).toBe('/project/infra/task/hosts');
  });

  it('shows the name once when the task has the name of its project', () => {
    const same = { ...row('hosts'), project_display_name: 'treefmt-nix', task_display_name: 'treefmt-nix' };
    const shown = render(null, () => of({ ...PAGE, tasks: [same] })).root.querySelector<HTMLElement>('gr-row .name')!;
    expect(shown.textContent?.trim()).toBe('treefmt-nix');
    expect(shown.title).toBe('treefmt-nix (infra/hosts)');
  });

  it('counts builds blocked by a failed dependency apart from failed builds', async () => {
    const blocked = { ...row('hosts'), latest_evaluation_build_counts: builds({ dependency_failed: 224 }) };
    const { f, root } = render(null, () => of({ ...PAGE, tasks: [blocked] }));
    await settle(f);
    const passed = root.querySelector('gr-row .value')!;
    expect(passed.querySelector('small.tally-failed')).toBeNull();
    expect(passed.querySelector('small.tally-blocked')?.textContent).toBe('224 blocked');
    expect(root.querySelector('.meta .passed-on-phone .tally-blocked')?.textContent).toBe('224 blocked');
  });

  it.each([
    ['the building builds while nothing failed', { completed: 41, building: 3 }, '3 building'],
    ['the failed builds ahead of the building builds', { completed: 41, building: 3, failed: 4 }, '4 failed'],
  ])('names %s next to the built count', async (_, latestCounts, expected) => {
    const running = row('hosts');
    running.latest = { ...running.latest!, status: 'Building' };
    running.latest_evaluation_build_counts = builds(latestCounts);
    const { f, root } = render(null, () => of({ ...PAGE, tasks: [running] }));
    await settle(f);
    expect(root.querySelector('gr-row .value small[class^="tally-"]')?.textContent).toBe(expected);
  });

  it('stretches one link over the row that opens the task', () => {
    const row = render(null, () => of(PAGE)).root.querySelector('gr-row')!;
    const links = row.querySelectorAll<HTMLAnchorElement>('a.row-link');
    expect(links.length).toBe(1);
    expect(links[0].getAttribute('href')).toBe('/project/infra/task/hosts');
    expect(row.querySelector('.row')?.classList).toContain('is-link');
  });

  it('offers View all only when more rows exist and writes the first page into the url', () => {
    const { root } = render(null, () => of(PAGE));
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigate').mockResolvedValue(true);
    expect(root.querySelector('.show-all')?.textContent).toContain('View all 12');
    (root.querySelector('.show-all') as HTMLElement).click();
    expect(navigate).toHaveBeenCalledWith([], expect.objectContaining({ queryParams: { page: 1 } }));
    TestBed.resetTestingModule();
    expect(render(null, () => of({ ...PAGE, total: 1 })).root.querySelector('.show-all')).toBeNull();
  });

  it('pages by 25 from the page in the url and goes back to the top 10 on Show less', () => {
    const { tasks, root } = render(null, () => of(PAGE), { page: '1' });
    expect(tasks).toHaveBeenLastCalledWith(null, 1, 25, 60);
    expect(root.querySelector('.show-all')).toBeNull();
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigate').mockResolvedValue(true);
    (root.querySelector('[data-testid="collapse-task-table-button"]') as HTMLElement).click();
    expect(navigate).toHaveBeenCalledWith([], expect.objectContaining({ queryParams: { page: null } }));
  });

  it('ignores a page in the url that is not a positive whole number', () => {
    const { tasks } = render(null, () => of(PAGE), { page: 'x' });
    expect(tasks).toHaveBeenLastCalledWith(null, 1, 10, 60);
  });

  it('loads the tasks once and shows the newest bars that fit a narrow column', () => {
    vi.spyOn(HTMLElement.prototype, 'clientWidth', 'get').mockReturnValue(140);
    const history = Array.from({ length: 60 }, (_, i) => ({ id: `e${i}`, status: 'Completed' as const, created_at: '2026-09-23T10:00:00' }));
    const { f, tasks, root } = render(null, () => of({ ...PAGE, tasks: [{ ...row('hosts'), history }] }));
    f.detectChanges();
    f.detectChanges();
    expect(tasks).toHaveBeenCalledTimes(1);
    const bars = root.querySelectorAll<HTMLAnchorElement>('.history .bar');
    expect(bars.length).toBe(20);
    expect(bars[19].getAttribute('href')).toContain('e59');
  });

  it('holds the list with placeholder rows until the tasks arrive', async () => {
    const { f, root } = render(null, () => NEVER);
    await settle(f);
    const list = root.querySelector('gr-row-list')!;
    expect(list.getAttribute('aria-busy')).toBe('true');
    expect(list.querySelectorAll('gr-row').length).toBeGreaterThan(0);
    expect(list.querySelector('gr-row a')).toBeNull();
    expect(list.querySelector('gr-skeleton')).not.toBeNull();
  });

  it('shows a failed load under the heading with Try Again and the rows after the retry', () => {
    let calls = 0;
    const { f, root } = render(null, () => (++calls === 1 ? throwError(() => ({ status: 500, message: 'database is down' })) : of(PAGE)));
    expect(root.querySelector('h2')?.textContent).toBe('Tasks');
    expect(root.querySelector('.gr-load-state__error')?.textContent).toContain('Failed to load tasks');
    expect(root.querySelector('.gr-load-state__error')?.textContent).toContain('database is down');
    root.querySelector<HTMLButtonElement>('.gr-load-state__error button')!.click();
    f.detectChanges();
    expect(root.querySelector('.gr-load-state__error')).toBeNull();
    expect(root.querySelectorAll('gr-row').length).toBe(1);
  });

  it('keeps the heading and says so when the user sees no task at all', () => {
    const { root } = render(null, () => of({ ...PAGE, counts: { all: 0, failing: 0, starred: 0 }, total: 0, tasks: [] }));
    expect(root.querySelector('h2')?.textContent).toBe('Tasks');
    expect(root.querySelector('gr-empty-state')?.textContent).toContain('No tasks yet');
    expect(root.querySelector('gr-tab-switch')).toBeNull();
  });

  it('moves a page in the url past the last page to the last page', () => {
    const navigate = vi.spyOn(Router.prototype, 'navigate').mockResolvedValue(true);
    render(null, () => of({ ...PAGE, total: 30 }), { page: '5' });
    expect(navigate).toHaveBeenCalledWith([], expect.objectContaining({ queryParams: { page: 2 }, replaceUrl: true }));
  });

  it('drops the column captions over a filter without tasks and names the empty filter', () => {
    const { root } = render('failing', () => of({ ...PAGE, counts: { all: 12, failing: 0, starred: 0 }, total: 0, tasks: [] }));
    expect(chipLabels(root)).toEqual(['All 12', 'Failing 0']);
    expect(root.querySelector('.columns')).toBeNull();
    expect(root.querySelector('gr-empty-state')?.textContent).toContain('No failing tasks');
  });

  it('hides the whole block on 403', () => {
    const { root } = render(null, () => throwError(() => ({ status: 403 })));
    expect(root.textContent!.trim()).toBe('');
  });
});
