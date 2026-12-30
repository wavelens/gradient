/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { ActivatedRoute, Router, convertToParamMap, provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { EMPTY, Observable, Subject, catchError, of, throwError } from 'rxjs';
import { vi } from 'vitest';
import { ApiError } from '@core/services/api.service';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { NotifyService } from '@core/services/notify.service';
import { ProjectGitRepositoryService } from '@core/services/project-git-repository.service';
import { TasksService } from '@core/services/tasks.service';
import { projectRouteStub } from '@core/resolvers/access-route.testing';
import { AccessState, ProjectTaskRepositorySummary, SyncOutcome } from '@core/models';
import { ConfirmRequest, ConfirmService } from '@shared/confirm';
import {
  ProjectRepositoryComponent,
  describeSyncOutcome,
  repositoryRemovalConsequence,
  splitAtBackticks,
} from './project-repository.component';
import { buttonIn, chooseOption, connection, settled, web } from './project-repository.testing';

const editor: AccessState = { managed: false, canEdit: true, canTrigger: true };
const viewer: AccessState = { managed: false, canEdit: false, canTrigger: false };
const inManagedProject: AccessState = { ...editor, managed: true };
const unconnected = { git_host_connection: null, git_host_connection_display_name: null, sync_on_push: false };
const outcome: SyncOutcome = { commit_hash: 'abc', created_tasks: ['web-main'], updated_tasks: ['a', 'b'], deactivated_tasks: [] };

async function setup(fields: Partial<ProjectTaskRepositorySummary> = {}, access: AccessState = editor) {
  const repository = { ...web, ...fields };
  const service = {
    list: vi.fn((): Observable<ProjectTaskRepositorySummary[]> => of([{ ...web, id: 'other' }, repository])),
    setGitRepoHostConnection: vi.fn((): Observable<ProjectTaskRepositorySummary> => of(repository)),
    syncTasks: vi.fn((): Observable<SyncOutcome> => of(outcome)),
    remove: vi.fn((): Observable<boolean> => of(true)),
  };
  const notify = { success: vi.fn(), failure: vi.fn() };
  const confirm = vi.fn((request: ConfirmRequest): Observable<unknown> => request.action());
  const deleteTask = vi.fn((): Observable<string> => of(''));
  const route = projectRouteStub('acme', access);
  Object.assign(route.snapshot!, { paramMap: convertToParamMap({ project: 'acme', repositoryId: 'r1' }) });
  TestBed.configureTestingModule({
    imports: [ProjectRepositoryComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      { provide: ActivatedRoute, useValue: route },
      { provide: ProjectGitRepositoryService, useValue: service },
      { provide: GitHostConnectionsApi, useValue: { list: vi.fn(() => of([connection('c1', 'Acme GitHub'), connection('c2', 'Backup GitHub')])) } },
      { provide: NotifyService, useValue: notify },
      { provide: ConfirmService, useValue: { confirm } },
      { provide: TasksService, useValue: { deleteTask } },
    ],
  });
  const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
  const fixture: ComponentFixture<ProjectRepositoryComponent> = TestBed.createComponent(ProjectRepositoryComponent);
  await settled(fixture);
  const element = fixture.nativeElement as HTMLElement;
  const part = (testId: string) => element.querySelector(`[data-testid="${testId}"]`);
  return { fixture, element, part, service, notify, confirm, deleteTask, navigate };
}

describe('ProjectRepositoryComponent', () => {
  it('shows the address, commit, connection and tasks of the repository in the URL', async () => {
    const { element, part } = await setup();
    expect(element.querySelector('h1')?.textContent).toContain('acme/web');
    expect(element.querySelector(`a[href="${web.repository}"]`)?.textContent).toBe(web.repository);
    expect(element.textContent).toContain('Tasks from commit');
    expect(element.querySelector('gr-row a[href="/project/acme/git-host-connections"]')?.textContent).toBe('Acme GitHub');
    expect(part('push-sync')?.textContent).toContain('Pushes on this connection start a sync.');
    expect(element.querySelector('a[href="/project/acme/task/web-main"]')).not.toBeNull();
    expect(element.textContent).toContain('Inactive');
    expect(part('push-badge')).toBeNull();
    expect(part('sync-error')).toBeNull();
  });

  it.each([
    { fields: unconnected, access: editor, text: 'Pushes start no sync.', button: 'Select connection' },
    { fields: unconnected, access: viewer, text: 'Pushes start no sync.', button: null },
    { fields: { ...unconnected, managed: true }, access: inManagedProject, text: 'No connection in the state file.', button: null },
    { fields: { sync_on_push: false }, access: editor, text: "doesn't receive events", button: 'Change connection' },
  ])('explains missing push syncs with "$text"', async ({ fields, access, text, button }) => {
    const { element, part } = await setup(fields, access);
    expect(part('push-badge')?.textContent).toBe('No sync on push');
    expect(part('push-sync')?.textContent).toContain(text);
    expect(buttonIn(element, 'connection')?.textContent?.trim() ?? null).toBe(button);
  });

  it('shows the error of a failed sync with quoted names as code', async () => {
    const { part } = await setup({ last_sync_failed: true, last_sync_error: 'unknown field `url`, expected `wildcard`' });
    expect(part('sync-error')?.querySelector('.sync-error-text')?.textContent).toBe('unknown field url, expected wildcard');
    expect(Array.from(part('sync-error')!.querySelectorAll('code')).map((code) => code.textContent)).toEqual(['url', 'wildcard']);
    expect(splitAtBackticks('a ` alone')).toEqual([{ text: 'a ` alone', code: false }]);
  });

  it('links to the commit of a failed sync', async () => {
    const { part } = await setup({ last_sync_failed: true, last_sync_error: 'invalid', last_failed_commit_hash: 'fedcba9876543210' });
    expect(part('sync-error')?.querySelector(`a[href="${web.repository}/commit/fedcba9876543210"]`)?.textContent).toContain('Commit fedcba98');
  });

  it('tells an editor to start a sync after the fix', async () => {
    const { part } = await setup({ last_sync_failed: true, last_sync_error: 'invalid' });
    expect(part('sync-error')?.textContent).toContain('Start a sync after the fix.');
  });

  it('tells only a viewer who can see the reason of a failed sync', async () => {
    const failed = { last_sync_failed: true, last_sync_error: null };
    const { part } = await setup(failed, viewer);
    expect(part('sync-error')?.textContent).toContain('Members with the role Write or Admin');
    expect(part('sync-error')?.querySelector('a[href="/project/acme/members"]')).not.toBeNull();
    TestBed.resetTestingModule();
    expect((await setup({ last_sync_failed: true, last_sync_error: 'invalid' })).element.textContent).not.toContain('Members with the role');
  });

  it('offers no action to a viewer', async () => {
    const { element } = await setup({}, viewer);
    expect(element.textContent).toContain('Read-only');
    for (const label of ['Sync', 'Change connection', 'Remove']) expect(buttonIn(element, label)).toBeNull();
  });

  it('allows only a sync for a repository from the state file', async () => {
    const { element } = await setup({ managed: true }, inManagedProject);
    expect(buttonIn(element, 'Sync')).not.toBeNull();
    expect(buttonIn(element, 'Change connection')).toBeNull();
    expect(buttonIn(element, 'Remove')).toBeNull();
  });

  it('allows only the removal without task deletion of a repository that the state file does not have', async () => {
    const { element, part, confirm } = await setup({ last_sync_failed: true, last_sync_error: 'invalid' }, inManagedProject);
    expect(element.textContent).toContain('remove it here');
    expect(part('sync-error')).toBeNull();
    expect(buttonIn(element, 'Sync')).toBeNull();
    expect(buttonIn(element, 'Change connection')).toBeNull();
    buttonIn(element, 'Remove')!.click();
    expect(confirm.mock.calls[0][0].checkGroups).toEqual([]);
    expect(confirm.mock.calls[0][0].consequence).toContain('web-main, web-old');
  });

  it('says that the project does not contain an unknown repository', async () => {
    expect((await setup({ id: 'r9' })).element.textContent).toContain('Repository not found');
  });

  it('syncs the repository, reports the changed tasks and reloads', async () => {
    const { element, service, notify } = await setup();
    buttonIn(element, 'Sync')!.click();
    expect(service.syncTasks).toHaveBeenCalledWith('acme', 'r1');
    expect(notify.success).toHaveBeenCalledWith('Sync finished: created web-main; updated a, b');
    expect(service.list).toHaveBeenCalledTimes(2);
  });

  it('reloads after a failed sync to show the stored error', async () => {
    const { element, service, notify } = await setup();
    const refusal = new ApiError('Unknown field wildcards', 400);
    service.syncTasks.mockReturnValue(throwError(() => refusal));
    buttonIn(element, 'Sync')!.click();
    expect(notify.failure).toHaveBeenCalledWith('Failed to sync acme/web', refusal);
    expect(service.list).toHaveBeenCalledTimes(2);
  });

  it('keeps the newest state when an older request answers later', async () => {
    const { fixture, element, service } = await setup();
    const answers = [new Subject<ProjectTaskRepositorySummary[]>(), new Subject<ProjectTaskRepositorySummary[]>()];
    service.list.mockReturnValueOnce(answers[0]).mockReturnValueOnce(answers[1]);
    buttonIn(element, 'Sync')!.click();
    await settled(fixture);
    buttonIn(element, 'Sync')!.click();
    answers[1].next([{ ...web, tasks: [] }]);
    answers[0].next([web]);
    await settled(fixture);
    expect(element.textContent).toContain('No tasks');
  });

  it('keeps the page and reports the reason after a failed reload', async () => {
    const { fixture, element, service, notify } = await setup();
    const failure = new ApiError('Database is down', 500);
    service.list.mockReturnValueOnce(throwError(() => failure));
    buttonIn(element, 'Sync')!.click();
    await settled(fixture);
    expect(notify.failure).toHaveBeenCalledWith('Failed to reload the repository', failure);
    expect(element.textContent).toContain(web.repository);
  });

  it('shows the reason and a retry after the first load failed', async () => {
    const { fixture, element, service } = await setup({ id: 'r9' });
    service.list.mockReturnValueOnce(throwError(() => new ApiError('Database is down', 500)));
    fixture.componentInstance['loadRepository']();
    await settled(fixture);
    expect(element.textContent).toContain('Failed to load the repository');
    service.list.mockReturnValueOnce(of([web]));
    buttonIn(element, 'Try Again')!.click();
    await settled(fixture);
    expect(element.textContent).toContain(web.repository);
  });

  it.each([
    { failed: false, message: 'Connection saved' },
    { failed: true, message: 'Connection saved, but the sync failed.' },
  ])('changes the connection, reports "$message" and shows the result', async ({ failed, message }) => {
    const { fixture, element, part, service, notify } = await setup();
    service.setGitRepoHostConnection.mockReturnValue(of({ ...web, last_sync_failed: failed, last_sync_error: failed ? 'invalid' : null }));
    buttonIn(element, 'Change connection')!.click();
    await settled(fixture);
    await chooseOption(fixture, 'project-repository-connection', 'Backup GitHub');
    buttonIn(document.querySelector('[role="dialog"]')!, 'Save')!.click();
    await settled(fixture);
    expect(service.setGitRepoHostConnection).toHaveBeenCalledWith('acme', 'r1', 'c2');
    if (failed) expect(notify.failure).toHaveBeenCalledWith(message, null);
    else expect(notify.success).toHaveBeenCalledWith(message);
    expect(part('sync-error') !== null).toBe(failed);
  });

  it('keeps the tasks of a removed repository by default and returns to the list', async () => {
    const { element, service, notify, confirm, deleteTask, navigate } = await setup();
    buttonIn(element, 'Remove')!.click();
    const request = confirm.mock.calls[0][0];
    expect(request).toMatchObject({ title: 'Remove repository', target: web.repository });
    expect(request.checkGroups?.[0].items.map(({ value, label }) => [value, label])).toEqual([['web-main', 'web-main'], ['web-old', 'web-old']]);
    expect(service.remove).toHaveBeenCalledWith('acme', 'r1');
    expect(deleteTask).not.toHaveBeenCalled();
    expect(notify.success).toHaveBeenCalledWith('Repository removed');
    expect(String(navigate.mock.calls[0][0])).toBe('/project/acme/repositories');
  });

  it('deletes the selected tasks after the removal and names each task that failed', async () => {
    const { element, service, notify, confirm, deleteTask } = await setup();
    const refusal = new ApiError('An evaluation is in progress.', 409);
    deleteTask.mockReturnValueOnce(of('')).mockReturnValueOnce(throwError(() => refusal));
    confirm.mockImplementation((request) => request.action(['web-main', 'web-old']));
    buttonIn(element, 'Remove')!.click();
    expect(deleteTask.mock.calls).toEqual([['acme', 'web-main', 0], ['acme', 'web-old', 0]]);
    expect(service.remove.mock.invocationCallOrder[0]).toBeLessThan(deleteTask.mock.invocationCallOrder[0]);
    expect(notify.failure).toHaveBeenCalledWith('Repository removed, but the deletion failed for web-old', refusal);
    expect(notify.success).not.toHaveBeenCalled();
  });

  it('links the settings of a task that has published SBOMs', async () => {
    const { element, notify, confirm, deleteTask, navigate } = await setup();
    deleteTask
      .mockReturnValueOnce(throwError(() => new ApiError('An evaluation is in progress.', 409)))
      .mockReturnValueOnce(throwError(() => new ApiError('Set `delete_published_sboms=2` to delete them too.', 409, undefined, undefined, undefined, 2)));
    confirm.mockImplementation((request) => request.action(['web-main', 'web-old']));
    buttonIn(element, 'Remove')!.click();
    const [summary, error, action] = notify.failure.mock.calls[0];
    expect(summary).toBe('Repository removed, but the deletion failed for web-main, web-old');
    expect((error as ApiError).message).toBe('Task web-old has published SBOMs. Delete the task in its settings.');
    expect(action?.label).toBe('Task settings');
    action?.command();
    expect(String(navigate.mock.calls.at(-1)![0])).toBe('/project/acme/task/web-old/settings');
  });

  it('deletes no task and stays on the page when the removal fails', async () => {
    const { element, service, confirm, deleteTask, navigate } = await setup();
    service.remove.mockReturnValue(throwError(() => new ApiError('Forbidden', 403)));
    confirm.mockImplementation((request) => request.action(['web-main']).pipe(catchError(() => EMPTY)));
    buttonIn(element, 'Remove')!.click();
    expect(deleteTask).not.toHaveBeenCalled();
    expect(navigate).not.toHaveBeenCalled();
  });

  it('describes a sync without changes, many changed tasks and a removal without tasks', () => {
    const unchanged: SyncOutcome = { commit_hash: 'abc', created_tasks: [], updated_tasks: [], deactivated_tasks: [] };
    expect(describeSyncOutcome(unchanged)).toBe('Sync finished: no changes');
    expect(describeSyncOutcome({ ...unchanged, created_tasks: ['a', 'b', 'c', 'd', 'e', 'f'] })).toBe('Sync finished: created 6 tasks');
    expect(repositoryRemovalConsequence([], true)).toBe('This repository has no tasks in the project.');
  });
});
