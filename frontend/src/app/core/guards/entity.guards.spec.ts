/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import {
  ActivatedRouteSnapshot,
  CanActivateFn,
  RedirectCommand,
  Router,
  RouterStateSnapshot,
  UrlTree,
  convertToParamMap,
  provideRouter,
} from '@angular/router';
import { Observable, firstValueFrom, isObservable, of, throwError } from 'rxjs';
import { MessageService } from '@gradient/ui/ui';
import { ApiError } from '@core/services/api.service';
import { AuthService } from '@core/services/auth.service';
import { links } from '@shared/routing';
import { EvaluationsService } from '@core/services/evaluations.service';
import { ExecJobsService } from '@core/services/exec-jobs.service';
import { ProjectsService } from '@core/services/projects.service';
import { TasksService } from '@core/services/tasks.service';
import { TeamsService } from '@core/services/teams.service';
import { WorkersService } from '@core/services/workers.service';
import { taskAccessResolver } from '@core/resolvers/task-access.resolver';
import { cacheAccessResolver } from '@core/resolvers/cache-access.resolver';
import { evaluationAccessResolver } from '@core/resolvers/evaluation-access.resolver';
import { teamAccessResolver } from '@core/resolvers/team-access.resolver';
import { CachesService } from '@core/services/caches.service';
import { adminGuard } from './admin.guard';
import { assignedJobDetailGuard, clusterJobBoardGuard } from '../../features/board/board.routes';
import {
  buildOrEvaluationAccessGuard,
  entryPointEvalQueryParameterMissingGuard,
  execJobInTaskGuard,
  workerInProjectGuard,
} from './entity.guards';
import { BoardService } from '@core/services/board.service';
import { projectAccessResolver } from '@core/resolvers/project-access.resolver';

const URL = '/project/acme/somewhere';
const refused = (status: number) => throwError(() => new ApiError('refused', status));

function configure(services: Record<string, unknown>, user: { superuser: boolean } | null = { superuser: false }) {
  const fakes = {
    projects: { getProject: () => of({ permissions: [] }) },
    tasks: { getTask: () => of({ id: 't1' }) },
    caches: { getCache: () => of({}) },
    teams: { get: () => of({}) },
    evaluations: { getEvaluation: () => of({ task: 't1', task_name: 'demo', project_name: 'acme' }), getBuild: () => of({ id: 'b1', evaluation: 'e1' }) },
    board: { getJob: () => of({}), getPendingJobs: () => of({ jobs: [] }), getClusterJob: () => of({}) },
    execJobs: { get: () => of({ project: 'acme', task: 'demo' }) },
    workers: { getWorkers: () => of([{ worker_id: 'w1' }]) },
    ...services,
  };
  TestBed.configureTestingModule({
    providers: [
      provideRouter([]),
      { provide: ProjectsService, useValue: fakes.projects },
      { provide: TasksService, useValue: fakes.tasks },
      { provide: CachesService, useValue: fakes.caches },
      { provide: TeamsService, useValue: fakes.teams },
      { provide: EvaluationsService, useValue: fakes.evaluations },
      { provide: ExecJobsService, useValue: fakes.execJobs },
      { provide: WorkersService, useValue: fakes.workers },
      { provide: BoardService, useValue: fakes.board },
      {
        provide: AuthService,
        useValue: { initialized$: of(true), resolveSession: () => of(!!user), serverUnreachable: () => false, user: () => user, isAuthenticated: () => !!user, stillSignedIn: () => of(!!user), getSignInPageUrl: (next: string) => links.login(next) },
      },
    ],
  });
}

async function outcome(guard: CanActivateFn, params: Record<string, string>, data: Record<string, unknown> = {}): Promise<unknown> {
  const result = TestBed.runInInjectionContext(() =>
    guard({ paramMap: convertToParamMap(params), data } as ActivatedRouteSnapshot, { url: URL } as RouterStateSnapshot),
  );
  return isObservable(result) ? firstValueFrom(result as Observable<unknown>, { defaultValue: 'cancelled' }) : result;
}

function page(result: unknown): string {
  expect(result).toBeInstanceOf(RedirectCommand);
  const command = result as RedirectCommand;
  expect(command.navigationBehaviorOptions?.browserUrl).toBe(URL);
  return TestBed.inject(Router).serializeUrl(command.redirectTo);
}

describe('not-found or no-access page', () => {
  it('replaces a project a signed-in visitor cannot see', async () => {
    configure({ projects: { getProject: () => refused(404) } });
    expect(page(await outcome(projectAccessResolver as unknown as CanActivateFn, { project: 'acme' }))).toBe(
      `/error/404?kind=project&name=acme&back=%2Fprojects&from=${encodeURIComponent(URL)}`,
    );
  });

  it('sends an anonymous visitor of a hidden project, task or cache to sign-in and back', async () => {
    const login = `/account/login?next=${encodeURIComponent(URL)}`;
    const redirect = (result: unknown) => {
      expect(result).toBeInstanceOf(RedirectCommand);
      return TestBed.inject(Router).serializeUrl((result as RedirectCommand).redirectTo);
    };
    configure({ projects: { getProject: () => refused(404) }, tasks: { getTask: () => refused(403) }, caches: { getCache: () => refused(404) } }, null);
    expect(redirect(await outcome(projectAccessResolver as unknown as CanActivateFn, { project: 'acme' }))).toBe(login);
    expect(redirect(await outcome(taskAccessResolver as unknown as CanActivateFn, { project: 'acme', task: 'demo' }))).toBe(login);
    expect(redirect(await outcome(cacheAccessResolver as unknown as CanActivateFn, { cache: 'store' }))).toBe(login);
  });

  it('lets a visible project through', async () => {
    configure({});
    expect(await outcome(projectAccessResolver as unknown as CanActivateFn, { project: 'acme' })).toEqual({ project: { permissions: [] } });
  });

  it('replaces a task without access and links back to its project when the project is readable', async () => {
    configure({ tasks: { getTask: () => refused(403) } });
    expect(page(await outcome(taskAccessResolver as unknown as CanActivateFn, { project: 'acme', task: 'demo' }))).toContain(
      'kind=task&name=demo&back=%2Fproject%2Facme',
    );
  });

  it('links back to the project list when the parent project is hidden too', async () => {
    configure({ tasks: { getTask: () => refused(403) }, projects: { getProject: () => refused(404) } });
    expect(page(await outcome(taskAccessResolver as unknown as CanActivateFn, { project: 'acme', task: 'demo' }))).toContain(
      'kind=task&name=demo&back=%2Fprojects&',
    );
  });

  it('replaces a missing cache', async () => {
    configure({ caches: { getCache: () => refused(404) } });
    expect(page(await outcome(cacheAccessResolver as unknown as CanActivateFn, { cache: 'private' }))).toContain('kind=cache&name=private');
  });

  it('replaces a missing team', async () => {
    configure({ teams: { get: () => refused(404) } });
    expect(page(await outcome(teamAccessResolver as unknown as CanActivateFn, { team: 'qa' }))).toContain('kind=team&name=qa&back=%2Fteams');
  });

  it('replaces an evaluation that belongs to another project', async () => {
    configure({ tasks: { getTask: () => of({ id: 'other-task' }) } });
    expect(page(await outcome(evaluationAccessResolver as unknown as CanActivateFn, { project: 'acme', evaluationId: 'e1' }))).toContain('kind=evaluation&back=%2Fproject%2Facme&');
  });

  it('hands an evaluation of the project and its task to the page', async () => {
    configure({});
    expect(await outcome(evaluationAccessResolver as unknown as CanActivateFn, { project: 'acme', evaluationId: 'e1' })).toEqual({
      evaluation: { task: 't1', task_name: 'demo', project_name: 'acme' },
      task: { id: 't1' },
    });
  });

  it('replaces an exec job opened under another task', async () => {
    configure({ execJobs: { get: () => of({ project: 'acme', task: 'other' }) } });
    expect(page(await outcome(execJobInTaskGuard, { project: 'acme', task: 'demo', job: 'j1' }))).toContain(
      'kind=execJob&back=%2Fproject%2Facme&',
    );
  });

  it('names no raw id and leads back to the projects when the exec job and its project are hidden', async () => {
    configure({ execJobs: { get: () => refused(404) }, projects: { getProject: () => refused(404) } });
    expect(page(await outcome(execJobInTaskGuard, { project: 'acme', task: 'demo', job: 'j1' }))).toBe(
      `/error/404?kind=execJob&back=%2Fprojects&from=${encodeURIComponent(URL)}`,
    );
  });

  it.each<{ path: string; params: Record<string, string>; kind: string }>([
    { path: 'artefacts', params: { project: 'acme', buildId: 'b9' }, kind: 'build' },
    { path: 'build closure', params: { project: 'acme', kind: 'build', id: 'b9' }, kind: 'build' },
    { path: 'evaluation closure', params: { project: 'acme', kind: 'eval', id: 'b9' }, kind: 'evaluation' },
  ])('replaces a missing id on the $path page', async ({ params, kind }) => {
    configure({ evaluations: { getEvaluation: () => refused(404), getBuild: () => refused(404) } });
    expect(page(await outcome(buildOrEvaluationAccessGuard, params))).toContain(`kind=${kind}&back=%2Fproject%2Facme&`);
  });

  it.each<{ path: string; params: Record<string, string> }>([
    { path: 'artefacts', params: { project: 'acme', buildId: 'b9' } },
    { path: 'evaluation closure', params: { project: 'acme', kind: 'eval', id: 'e9' } },
  ])('redirects the $path page under another project to the same page under the owning project', async ({ params }) => {
    const getEvaluation = vi.fn(() => of({ project_name: 'infra' }));
    configure({ evaluations: { getEvaluation, getBuild: () => of({ id: 'b9', evaluation: 'e9' }) } });
    const result = await outcome(buildOrEvaluationAccessGuard, params);
    expect(result).toBeInstanceOf(RedirectCommand);
    expect(TestBed.inject(Router).serializeUrl((result as RedirectCommand).redirectTo)).toBe('/project/infra/somewhere');
    expect(getEvaluation).toHaveBeenCalledWith('e9');
  });

  it('Replace a nonexistent job on the assigned job page', async () => {
    configure({ board: { getJob: () => refused(404) } });
    expect(page(await outcome(assignedJobDetailGuard, { id: 'gone' }))).toContain('kind=job&back=%2Fboard%2Foverview');
  });

  it('replaces a malformed id the server rejects with the not-found page', async () => {
    configure({ board: { getJob: () => refused(400), getClusterJob: () => refused(400) } });
    expect(page(await outcome(assignedJobDetailGuard, { id: 'notauuid' }))).toContain('/error/404?kind=job&back=');
    expect(page(await outcome(clusterJobBoardGuard, { id: 'notauuid' }))).toContain('/error/404?kind=clusterJob&back=');
  });

  it('replaces a missing cluster job', async () => {
    configure({ board: { getClusterJob: () => refused(404) } });
    expect(page(await outcome(clusterJobBoardGuard, { id: 'c1' }))).toContain('kind=clusterJob&back=');
  });

  it('replaces an unknown worker', async () => {
    configure({});
    expect(page(await outcome(workerInProjectGuard, { project: 'acme', workerId: 'nope' }))).toContain('kind=worker&name=nope');
  });

  it('leaves an unreachable server to the error page the interceptor shows', async () => {
    configure({ teams: { get: () => refused(503) } });
    expect(await outcome(teamAccessResolver as unknown as CanActivateFn, { team: 'qa' })).toBe('cancelled');
  });

  it('shows the server error page for other failures', async () => {
    configure({ teams: { get: () => refused(500) } });
    expect(page(await outcome(teamAccessResolver as unknown as CanActivateFn, { team: 'qa' }))).toContain('/error/500');
  });

  it('shows the admin-only page to a signed-in user without superuser rights', async () => {
    configure({});
    expect(page(await outcome(adminGuard, {}))).toBe(`/error/403?only=admin&from=${encodeURIComponent(URL)}`);
  });

  it('lets a superuser into admin pages', async () => {
    configure({}, { superuser: true });
    expect(await outcome(adminGuard, {})).toBe(true);
  });
});

describe('entryPointEvalQueryParameterMissingGuard', () => {
  const run = (query: Record<string, string>) =>
    TestBed.runInInjectionContext(() =>
      entryPointEvalQueryParameterMissingGuard(
        { paramMap: convertToParamMap({ project: 'acme', task: 'demo' }), queryParamMap: convertToParamMap(query) } as ActivatedRouteSnapshot,
        { url: URL } as RouterStateSnapshot,
      ),
    );

  it('opens the page for a named entry point', () => {
    configure({});
    expect(run({ eval: 'packages.x86_64-linux.hello' })).toBe(true);
  });

  it('sends a link without an entry point to the task metrics and says why', () => {
    configure({});
    const add = vi.spyOn(TestBed.inject(MessageService), 'add');
    expect(TestBed.inject(Router).serializeUrl(run({}) as UrlTree)).toBe('/project/acme/task/demo/metrics');
    expect(add).toHaveBeenCalledWith(expect.objectContaining({ summary: 'Select an entry point to view metrics for that entry point.' }));
  });
});
