/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ActivatedRouteSnapshot, Route, Routes, UrlTree, convertToParamMap } from '@angular/router';
import { routes } from '../../app.routes';
import { links, readBuildOrigin, readInAppNextPathFromRouteSnapshot, withNextPath } from './links';

function matches(config: readonly Route[], segments: readonly string[]): boolean {
  return config.some((route) => {
    if (route.path === undefined || route.path === '**') return false;
    const pattern = route.path === '' ? [] : route.path.split('/');
    if (pattern.length > segments.length) return false;
    const fits = pattern.every((part, i) => part.startsWith(':') || part === segments[i]);
    if (!fits) return false;
    const rest = segments.slice(pattern.length);
    if (route.children) return matches(route.children, rest);
    return rest.length === 0;
  });
}

async function awaitLoadChildrenCallbacksAndReturnRoutesWithPlainChildren(config: readonly Route[]): Promise<Route[]> {
  return Promise.all(config.map(async (route) => {
    const children = route.loadChildren ? ((await route.loadChildren()) as Routes) : route.children;
    return children ? { ...route, children: await awaitLoadChildrenCallbacksAndReturnRoutesWithPlainChildren(children) } : route;
  }));
}

function path(tree: UrlTree): string[] {
  return tree.root.children['primary']?.segments.map((segment) => segment.path) ?? [];
}

const every: UrlTree[] = [
  links.dashboard(),
  links.login('/projects'),
  links.loginPageAfterSingleSignOnError('failed'),
  links.register(),
  links.passwordResetRequestUrl(),
  links.projects(),
  links.createProject(),
  links.project('p'),
  ...(['settings', 'members', 'repositories', 'workers', 'git-host-connections', 'secrets', 'keys', 'nix-channels', 'sbom', 'webhooks', 'notices', 'caches'] as const)
    .map((page) => links.projectPage('p', page)),
  links.projectRepository('p', 'r'),
  links.workerMetrics('p', 'w'),
  links.connectRepositoryPath('p', 42),
  links.connectRepositoryTaskCreate('p', 'https://github.com/acme/app'),
  links.subscribeToCache('p', 'c'),
  links.task('p', 't', 'e'),
  ...(['settings', 'triggers', 'actions', 'flake-inputs', 'attribute-rules', 'metrics'] as const).map((page) => links.taskPage('p', 't', page)),
  links.taskTriggerCreate('p', 't', 'reporter_push'),
  links.projectReleases('p'),
  links.releases('p', 't'),
  links.release('p', 't', 'product', 'release'),
  links.productSettings('p', 't', 'product'),
  links.publicProductSboms('product'),
  links.entryPointMetrics('p', 't', 'packages.x86_64-linux.hello'),
  links.execJob('p', 't', 'j', { node: 1, terminal: true }),
  links.evaluationLog('p', 'e', { build: 'b' }),
  links.buildLine('p', 'e', 'b', 2, 5),
  links.evaluationSummary('p', 'e'),
  links.artefacts('p', 'b', { task: 't', evaluation: 'e' }),
  links.dependencyTreeLink('p', 'b'),
  links.closure('p', 'build', 'b'),
  links.caches(),
  links.cache('c'),
  ...(['settings', 'members', 'upstream-caches', 'api-keys', 'nars', 'subscriptions', 'webhooks', 'notices'] as const)
    .map((page) => links.cachePage('c', page)),
  links.teams(),
  links.team('t'),
  links.teamPage('t', 'settings'),
  links.teamPage('t', 'members'),
  links.teamPage('t', 'webhooks'),
  links.teamPage('t', 'git-host-connections'),
  ...(['people', 'teams', 'pending', 'roles'] as const).flatMap((tab) => [links.membersPage('project', 'p', tab), links.membersPage('cache', 'c', tab)]),
  links.membersPage('team', 't'),
  links.membersPage('team', 't', 'pending'),
  ...(['overview', 'live', 'scheduler', 'throughput', 'durations', 'workers', 'cache', 'network', 'health', 'storage',
    'expensive'] as const).map((tab) => links.board(tab)),
  links.boardJob('j'),
  links.boardCluster('c'),
  links.boardPendingJob({ evaluation_id: 'e', build_id: 'b' }),
  links.boardExecJob({ project: 'p', task: 't', id: 'x', node_index: 0 }),
  links.createApiKeyPageForCache('c'),
  ...(['profile', 'keys', 'ssh-keys', 'sessions', 'invites', 'access'] as const).map((page) => links.settings(page)),
  ...(['overview', 'workers', 'storage', 'settings', 'git-host-connections', 'webhooks', 'notices'] as const).map((page) => links.admin(page)),
  links.githubAppInstallCallback(),
  links.userAccessPageUrl(),
  links.userAccessPageUrl('carol'),
  links.jobBoardPendingViewUrl(),
  links.gitHostConnection({ type: 'project', name: 'p' }, 'c'),
  links.gitHostConnection({ type: 'team', name: 't' }, 'c'),
  links.gitHostConnection({ type: 'instance' }, 'c'),
];

describe('links', () => {
  it('points every link at a route that exists', async () => {
    const config = await awaitLoadChildrenCallbacksAndReturnRoutesWithPlainChildren(routes);
    const missing = every.map(String).filter((_, i) => !matches(config, path(every[i])));
    expect(missing).toEqual([]);
  });

  it('opens the Members page of a project, cache or team on the given tab, People by default', () => {
    expect(String(links.membersPage('project', 'p'))).toBe('/project/p/members/people');
    expect(String(links.membersPage('cache', 'c', 'teams'))).toBe('/caches/c/members/teams');
    expect(String(links.membersPage('team', 't', 'pending'))).toBe('/team/t/members/pending');
  });

  it('opens a board exec job on its page under the task', () => {
    expect(String(links.boardExecJob({ project: 'infra', task: 'nightly', id: 'x1', node_index: 1 })))
      .toBe('/project/infra/task/nightly/exec/x1?node=1');
  });

  it('keeps the selected evaluation and build in the query and drops empty values', () => {
    expect(String(links.task('p', 't', 'e1'))).toBe('/project/p/task/t?eval=e1');
    expect(String(links.task('p', 't', null))).toBe('/project/p/task/t');
    expect(String(links.evaluationLog('p', 'e1', { build: 'b1' }))).toBe('/project/p/log/e1?build=b1');
    expect(String(links.evaluationLog('p', 'e1', { filter: 'b1' }))).toBe('/project/p/log/e1?filter=b1');
    expect(String(links.evaluationLog('p', 'e1', { messages: true }))).toBe('/project/p/log/e1?eval=1');
  });

  it('opens all task options of Connect repository even before the user typed a URL', () => {
    expect(String(links.connectRepositoryTaskCreate('p', 'git@host:a/b'))).toBe('/project/p/connect?repository=git@host:a%2Fb');
    expect(String(links.connectRepositoryTaskCreate('p', ''))).toBe('/project/p/connect?repository=');
  });

  it('opens a new trigger dialog for a task with the specified trigger type', () => {
    expect(String(links.taskTriggerCreate('p', 't', 'reporter_push'))).toBe('/project/p/task/t/triggers?new_trigger=reporter_push');
  });

  it('fills branches and tags of a new trigger', () => {
    expect(links.taskTriggerCreate('p', 't', 'reporter_push', { branches: ['!*'], tags: ['v*', '!*-rc*'] }).queryParams)
      .toEqual({ new_trigger: 'reporter_push', branches: '!*', tags: 'v*, !*-rc*' });
    expect(links.taskTriggerCreate('p', 't', 'polling', { branches: ['main'], tags: [] }).queryParams)
      .toEqual({ new_trigger: 'polling', branches: 'main' });
  });

  it('opens releases by id, so a new name never breaks a link', () => {
    expect(String(links.release('p', 't', 'product-id', 'release-id'))).toBe('/project/p/task/t/releases/product-id/release-id');
    expect(String(links.productSettings('p', 't', 'product-id'))).toBe('/project/p/task/t/releases/product-id/settings');
    expect(String(links.projectPage('p', 'sbom'))).toBe('/project/p/sbom');
  });

  it('links a build log line by build, attempt and line, without the sidebar filter', () => {
    expect(String(links.buildLine('p', 'e1', 'b1', 2, 40))).toBe('/project/p/log/e1?build=b1&attempt=2#L40');
    expect(String(links.buildLine('p', 'e1', 'b1', null, 7))).toBe('/project/p/log/e1?build=b1#L7');
  });

  it('opens a pending build on its own page, not on the first build of its evaluation', () => {
    expect(String(links.boardPendingJob({ evaluation_id: 'e1', build_id: 'b2' }))).toBe('/board/pending/b2');
    expect(String(links.boardPendingJob({ evaluation_id: 'e1', cluster_job: 'c1' }))).toBe('/board/clusters/c1');
  });

  it('shows a job of a cluster as its cluster job', () => {
    expect(String(links.boardJobOrCluster('d1', 'c1'))).toBe('/board/clusters/c1');
    expect(String(links.boardJobOrCluster('d1', null))).toBe('/board/jobs/d1');
    expect(links.boardJobOrCluster(null, undefined)).toBeUndefined();
  });

  it('Read evaluation from old `evalId` query parameter of bookmarked links', () => {
    expect(readBuildOrigin(convertToParamMap({ evalId: 'e1' }))).toEqual({ task: null, evaluation: 'e1' });
    expect(readBuildOrigin(convertToParamMap({ eval: 'e2', evalId: 'e1' })).evaluation).toBe('e2');
  });

  it('adds an in-app return path to a link and keeps its query', () => {
    expect(String(withNextPath(links.subscribeToCache('p', 'c'), '/project/p/task/t?eval=e'))).toBe('/project/p/caches?subscribe=c&next=%2Fproject%2Fp%2Ftask%2Ft%3Feval%3De');
    expect(String(withNextPath(links.projectPage('p', 'workers'), '//evil.example'))).toBe('/project/p/workers');
  });

  it('rejects next paths that point to another site', () => {
    const next = (value: string) => readInAppNextPathFromRouteSnapshot({ queryParamMap: convertToParamMap({ next: value }) } as ActivatedRouteSnapshot);
    expect(next('/projects?tab=1')).toBe('/projects?tab=1');
    expect(next('//evil.example')).toBeNull();
    expect(next('/\\evil.example')).toBeNull();
    expect(next('https://evil.example')).toBeNull();
  });
});
