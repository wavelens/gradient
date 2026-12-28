/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { ActivatedRoute, Router, provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { Observable, of, throwError } from 'rxjs';
import { vi } from 'vitest';
import { ApiError } from '@core/services/api.service';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { NotifyService } from '@core/services/notify.service';
import { ProjectGitRepositoryService } from '@core/services/project-git-repository.service';
import { projectRouteStub } from '@core/resolvers/access-route.testing';
import { AccessState, ProjectResponse, ProjectTaskRepositorySummary } from '@core/models';
import { ProjectRepositoriesComponent } from './project-repositories.component';
import { buttonIn, connection, settled, web } from './project-repository.testing';

const admin: AccessState = { managed: false, canEdit: true, canTrigger: true };
const viewer: AccessState = { managed: false, canEdit: false, canTrigger: false };

function setup(access: AccessState = admin, project: Partial<ProjectResponse> = {}, repositories: ProjectTaskRepositorySummary[] = [web]) {
  const service = {
    list: vi.fn((): Observable<ProjectTaskRepositorySummary[]> => of(repositories)),
    add: vi.fn((): Observable<ProjectTaskRepositorySummary> => of(web)),
  };
  const notify = { success: vi.fn(), failure: vi.fn() };
  TestBed.configureTestingModule({
    imports: [ProjectRepositoriesComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      { provide: ActivatedRoute, useFactory: () => projectRouteStub('acme', access, project) },
      { provide: ProjectGitRepositoryService, useValue: service },
      { provide: GitHostConnectionsApi, useValue: { list: vi.fn(() => of([connection('c1', 'Acme GitHub')])) } },
      { provide: NotifyService, useValue: notify },
    ],
  });
  const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
  const fixture: ComponentFixture<ProjectRepositoriesComponent> = TestBed.createComponent(ProjectRepositoriesComponent);
  return { fixture, element: fixture.nativeElement as HTMLElement, service, notify, navigate };
}

describe('ProjectRepositoriesComponent', () => {
  it('shows the path, task count and last sync of a repository and links to its page', async () => {
    const { fixture, element } = setup();
    await settled(fixture);
    const row = element.querySelector('gr-row')!;
    expect(row.querySelector('.repository-path')?.textContent).toBe('acme/web');
    expect(row.textContent).toContain('2 tasks');
    expect(row.textContent).toContain('Last sync');
    expect(row.querySelector('[data-testid="sync-badge"]')).toBeNull();
    expect(row.querySelector('button')).toBeNull();
    const link = row.querySelector('a')!;
    expect([link.getAttribute('href'), link.getAttribute('aria-label')]).toEqual(['/project/acme/repositories/r1', 'Open repository acme/web']);
  });

  it.each([
    { repository: { last_sync_failed: true, sync_on_push: false }, access: admin, badge: 'Sync failed' },
    { repository: { sync_on_push: false }, access: admin, badge: 'No sync on push' },
    { repository: { last_sync_failed: true }, access: { ...admin, managed: true }, badge: 'Not in the state file' },
  ])('shows only the badge "$badge"', async ({ repository, access, badge }) => {
    const { fixture, element } = setup(access, {}, [{ ...web, ...repository }]);
    await settled(fixture);
    expect(Array.from(element.querySelectorAll('gr-row gr-badge')).map((entry) => entry.textContent)).toEqual([badge]);
  });

  it('shows the whole address of a repository without a web page and the missing sync', async () => {
    const { fixture, element } = setup(admin, {}, [{ ...web, repository: 'git://git.example.org/team/repo', gradient_sync_finished_at: null }]);
    await settled(fixture);
    expect(element.querySelector('gr-row')?.textContent).toContain('git://git.example.org/team/repo');
    expect(element.querySelector('gr-row')?.textContent).toContain('No sync yet');
  });

  it('offers no new repository to a member without all three task permissions or in a project of the state file', async () => {
    const cases: [AccessState, Partial<ProjectResponse>][] = [
      [viewer, {}],
      [admin, { permissions: ['viewProject', 'createTask', 'editTask'] }],
      [{ ...admin, managed: true }, {}],
    ];
    for (const [access, project] of cases) {
      TestBed.resetTestingModule();
      const { fixture, element } = setup(access, project);
      await settled(fixture);
      expect(buttonIn(element, 'Add repository')).toBeNull();
    }
  });

  it('says that the last sync failed', async () => {
    const { fixture, element } = setup(admin, {}, [{ ...web, last_sync_failed: true }]);
    await settled(fixture);
    expect(element.querySelector('gr-row')?.textContent).toContain('Last sync failed');
  });

  it.each([
    { access: admin, expected: 'Add a repository' },
    { access: viewer, expected: 'Members with the role Write or Admin' },
    { access: { ...admin, managed: true }, expected: 'state file' },
  ])('explains an empty list with "$expected"', async ({ access, expected }) => {
    const { fixture, element } = setup(access, {}, []);
    await settled(fixture);
    expect(element.textContent).toContain(expected);
    expect(element.querySelector('a[href$="guides/tasks-in-gradient-toml/"]')).not.toBeNull();
  });

  it('shows the reason and a retry after the list failed to load', async () => {
    const { fixture, element, service } = setup();
    service.list.mockReturnValueOnce(throwError(() => new ApiError('Database is down', 500)));
    await settled(fixture);
    expect(element.textContent).toContain('Failed to load repositories');
    buttonIn(element, 'Try Again')!.click();
    await settled(fixture);
    expect(element.querySelector('gr-row')).not.toBeNull();
  });

  it.each([
    { failed: false, message: 'Repository added with 2 tasks' },
    { failed: true, message: 'Repository added, but the first sync failed.' },
  ])('adds a repository, reports "$message" and opens its page', async ({ failed, message }) => {
    const { fixture, element, service, notify, navigate } = setup();
    const added = { ...web, id: 'r5', repository: 'https://github.com/acme/site', last_sync_failed: failed };
    service.add.mockReturnValue(of(added));
    await settled(fixture);
    buttonIn(element, 'Add repository')!.click();
    await settled(fixture);
    const dialog = document.querySelector<HTMLElement>('[role="dialog"]')!;
    const field = dialog.querySelector<HTMLInputElement>('#project-repository-url')!;
    field.value = added.repository;
    field.dispatchEvent(new Event('input'));
    await settled(fixture);
    buttonIn(dialog, 'Add')!.click();
    await settled(fixture);
    if (failed) expect(notify.failure).toHaveBeenCalledWith(message, null);
    else expect(notify.success).toHaveBeenCalledWith(message);
    expect(String(navigate.mock.calls[0][0])).toBe('/project/acme/repositories/r5');
  });
});
