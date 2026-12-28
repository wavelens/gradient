/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { By } from '@angular/platform-browser';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { Observable, Subject, of, throwError } from 'rxjs';
import { TaskDetailsResponse, TaskRepositoryResponse } from '@core/models';
import { taskRepositoryStatusRepositoryReadableWithoutGitHostConnection } from './task-repository-status-check-test-fixtures.testing';
import { TasksService } from '@core/services/tasks.service';
import { ApiError } from '@core/services/api.service';
import { TaskRepositoryComponent } from './task-repository.component';
import { RepositoryAccessComponent } from './repository-access.component';
import { RepositoryGitHostConnectionComponent } from './repository-git-host-connection.component';
import { RepositoryIncomingEventsComponent } from './repository-incoming-events.component';
import { taskAccessData } from '@core/resolvers/access-route.testing';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';

const state: TaskRepositoryResponse = {
  repository: 'ssh://git@forgejo.example.com/acme/app.git',
  uses_ssh: true,
  deploy_key: 'ssh-ed25519 AAAAkey',
  fetch: { checked_at: '2026-01-01T10:00:00', ok_at: '2026-01-01T10:00:00', failed: false, error: null },
  recent_deliveries: [],
  chain: taskRepositoryStatusRepositoryReadableWithoutGitHostConnection,
  report_status: false,
  status_posts: [],
  available_connections: [],
  can_edit: true,
  can_manage_integrations: true,
};

function render(getRepository: () => unknown, member = true, canEdit = member, tasks: object = {}, query: Record<string, string> = {}, gitHostConnections: object = {}, task: Partial<TaskDetailsResponse> = {}) {
  const data = taskAccessData({ managed: false, canEdit, canTrigger: canEdit }, task);
  if (!member) data.taskAccess.task.permissions = [];
  TestBed.configureTestingModule({
    imports: [TaskRepositoryComponent],
    providers: [
      provideRouter([]),
      {
        provide: ActivatedRoute,
        useValue: {
          snapshot: { paramMap: convertToParamMap({ project: 'acme', task: 'app' }), queryParamMap: convertToParamMap(query) },
          parent: { data: of(data) },
        },
      },
      { provide: TasksService, useValue: { getRepository, getTaskInfo: () => of({ display_name: 'App' }), ...tasks } },
      { provide: GitHostConnectionsApi, useValue: gitHostConnections },
    ],
  });
  const fixture = TestBed.createComponent(TaskRepositoryComponent);
  fixture.detectChanges();
  return fixture;
}

describe('TaskRepositoryComponent', () => {
  it('places the four chain steps in chain order as page sections', () => {
    const getRepository = vi.fn(() => of(state));
    const el = render(getRepository).nativeElement as HTMLElement;
    expect(getRepository).toHaveBeenCalledWith('acme', 'app');
    expect(Array.from(el.querySelectorAll('h2')).map((heading) => heading.textContent)).toEqual([
      'Repository',
      'Connection',
      'Incoming Events',
      'Commit Status',
    ]);
    expect(el.querySelector('app-task-repository-status-check-summary')).toBeNull();
    expect(Array.from(el.querySelectorAll('textarea')).map((t) => t.value)).toContain('ssh-ed25519 AAAAkey');
  });

  it('provides the page with one primary button at the first step that needs action', () => {
    const chain = {
      ...taskRepositoryStatusRepositoryReadableWithoutGitHostConnection,
      repository: { state: 'failing' as const, detail: 'Repository fetch failed', action: { type: 'edit_repository_url' as const } },
      connection: { ...taskRepositoryStatusRepositoryReadableWithoutGitHostConnection.connection, action: { type: 'create_connection' as const, base_url: 'https://forgejo.example.com' } },
    };
    const el = render(() => of({ ...state, chain })).nativeElement as HTMLElement;
    const primary = Array.from(el.querySelectorAll('.gr-button--primary'));
    expect(primary.map((button) => button.getAttribute('data-testid'))).toEqual(['edit-repository-url']);
  });

  it('reloads the repository status once the GitHub App installation from the GitHub redirect shows up', () => {
    const getRepository = vi.fn(() => of(state));
    const list = vi.fn(() => of([{ id: 'c1', github_installation_id: 77 }]));
    const approveGitHubAppInstallation = vi.fn(() => of(true));
    render(getRepository, true, true, {}, { installation_id: '77', setup_action: 'install' }, { list, approveGitHubAppInstallation });
    expect(approveGitHubAppInstallation).toHaveBeenCalledWith('acme', 77, true);
    expect(list).toHaveBeenCalledWith({ type: 'project', name: 'acme' });
    expect(getRepository).toHaveBeenCalledTimes(2);
  });

  it('shows a load error with a retry instead of an empty page', () => {
    const el = render(() => throwError(() => new ApiError('boom', 500))).nativeElement as HTMLElement;
    expect(el.textContent).toContain('Failed to load repository');
  });

  it('shows a visitor outside the project no access and asks the server nothing', () => {
    const getRepository = vi.fn(() => of(state));
    const el = render(getRepository, false).nativeElement as HTMLElement;
    expect(getRepository).not.toHaveBeenCalled();
    expect(el.textContent).toContain('Only the members of this project can view this.');
    expect(el.textContent).not.toContain('Try Again');
  });

  it('tells a view-only member once in the title chip that the page is read-only', () => {
    const el = render(() => of({ ...state, can_edit: false, can_manage_integrations: false }), true, false).nativeElement as HTMLElement;
    expect(el.querySelectorAll('gr-message-banner').length).toBe(0);
    expect(el.querySelector('app-settings-access-state-badge')?.textContent).toContain('Only the admins of this project can change these settings.');
    expect(el.querySelector('[data-testid="read-only"]')).toBeNull();
  });

  it('asks before leaving with an unsaved repository URL', () => {
    const fixture = render(() => of(state));
    const access = fixture.debugElement.query(By.directive(RepositoryAccessComponent)).componentInstance as RepositoryAccessComponent;
    expect(fixture.componentInstance.canDeactivate()).toBe(true);
    access.startEdit();
    expect(fixture.componentInstance.canDeactivate()).toBe(true);
    access.draftUrl.set('ssh://git@forgejo.example.com/acme/other.git');
    expect(fixture.componentInstance.canDeactivate()).toBeInstanceOf(Observable);
    access.cancelEdit();
    expect(fixture.componentInstance.canDeactivate()).toBe(true);
  });

  it('discards a reload that a new reload replaced', () => {
    const requests = [new Subject<TaskRepositoryResponse>(), new Subject<TaskRepositoryResponse>(), new Subject<TaskRepositoryResponse>()];
    const getRepository = vi.fn(() => requests[getRepository.mock.calls.length - 1]);
    const fixture = render(getRepository);
    requests[0].next(state);
    fixture.componentInstance.load();
    fixture.componentInstance.load();
    expect(requests[1].observed).toBe(false);
    requests[2].next({ ...state, report_status: true });
    expect(fixture.componentInstance.state()?.report_status).toBe(true);
  });

  it('reloads the page when a section changes the chain', () => {
    const getRepository = vi.fn(() => of(state));
    const fixture = render(getRepository);
    const events = fixture.debugElement.query(By.directive(RepositoryIncomingEventsComponent)).componentInstance as RepositoryIncomingEventsComponent;
    events.changed.emit();
    expect(getRepository).toHaveBeenCalledTimes(2);
    const connection = fixture.debugElement.query(By.directive(RepositoryGitHostConnectionComponent)).componentInstance as RepositoryGitHostConnectionComponent;
    connection.changed.emit();
    expect(getRepository).toHaveBeenCalledTimes(3);
  });
});

describe('TaskRepositoryComponent - task defined in gradient.toml', () => {
  it('locks the repository URL and the connection', async () => {
    const definedInRepo = { source_repository: 'r1', repository: state.repository };
    const fixture = render(() => of({ ...state, can_create_connection: true }), true, true, {}, {}, {}, definedInRepo);
    await fixture.whenStable();
    fixture.detectChanges();
    const root = fixture.nativeElement as HTMLElement;
    expect(root.querySelector('[data-testid="defined-in-repository"]')).not.toBeNull();
    expect(root.querySelector('[data-testid="edit-repository-url"]')).toBeNull();
    expect(root.querySelector('[data-testid="new-connection"]')).toBeNull();
  });
});
