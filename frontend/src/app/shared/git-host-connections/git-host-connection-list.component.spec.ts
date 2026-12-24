/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, Router, convertToParamMap, provideRouter } from '@angular/router';
import { Subject, of, throwError } from 'rxjs';
import type {
  AccessState,
  AutoAddedTaskDefaults,
  CompletedGitHostOAuthConnection,
  GiteaOAuthAppConfig,
  GitHostConnectionOwner,
  GitHostConnectionResponse,
  GitHostConnectionSummary,
} from '@core/models';
import { ApiError, ApiService } from '@core/services/api.service';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { NotifyService } from '@core/services/notify.service';
import { ProjectsService } from '@core/services/projects.service';
import { ConfirmRequest, ConfirmService } from '@shared/confirm';
import { ConfigService } from '@core/services/config.service';
import { GitHostConnectionListComponent } from './git-host-connection-list.component';

const project: GitHostConnectionOwner = { type: 'project', name: 'acme' };
const writable: AccessState = { managed: false, canEdit: true, canTrigger: true };
const readOnly: AccessState = { managed: false, canEdit: false, canTrigger: false };

const own: GitHostConnectionSummary = {
  id: 'c1',
  owner: project,
  name: 'forgejo',
  display_name: 'Forgejo',
  git_host_type: 'forgejo',
  base_url: 'https://forgejo.example.com',
  receives_events: true,
  reports_status: true,
  can_manage: true,
  access_token_refreshes_automatically: false,
  refused_signature_count: 0,
  task_count: 0,
};

const inherited: GitHostConnectionSummary = {
  ...own,
  id: 'c2',
  owner: { type: 'team', name: 'platform' },
  name: 'team-gitlab',
  display_name: 'Team GitLab',
  git_host_type: 'gitlab',
  can_manage: false,
};

const teamGitHostConnectionOwner: GitHostConnectionOwner = { type: 'team', name: 'platform' };

const teamAdminManagedGitHostConnectionSummary: GitHostConnectionSummary = {
  ...own,
  id: 'c3',
  owner: teamGitHostConnectionOwner,
  name: 'team-forgejo',
  display_name: 'Team Forgejo',
};

const full: GitHostConnectionResponse = {
  ...own,
  managed: false,
  has_secret: true,
  has_access_token: true,
  access_token_refreshes_automatically: false,
  allowed_ips: [],
  webhook_url: 'https://ci.example.com/hooks/c1',
  created_by: 'u1',
  created_at: '2026-01-01T00:00:00Z',
};

function render(
  access: AccessState = writable,
  connections: GitHostConnectionSummary[] = [own, inherited],
  api: object = {},
  inputs: Record<string, unknown> = {},
  projectSummaries: object[] = [],
  giteaOauthAppConfig: GiteaOAuthAppConfig | null = null,
) {
  const notify = { success: vi.fn(), failure: vi.fn(), copyToClipboard: vi.fn(() => Promise.resolve()) };
  const confirm = vi.fn((request: ConfirmRequest) => request.action());
  const list = vi.fn(() => of(connections));
  TestBed.configureTestingModule({
    imports: [GitHostConnectionListComponent],
    providers: [
      provideRouter([]),
      { provide: GitHostConnectionsApi, useValue: { list, listDeliveries: () => of([]), ...api } },
      { provide: ProjectsService, useValue: { getAllProjects: () => of(projectSummaries) } },
      { provide: NotifyService, useValue: notify },
      { provide: ConfirmService, useValue: { confirm } },
      { provide: ConfigService, useValue: { giteaOauthAppConfig } },
    ],
  });
  const fixture = TestBed.createComponent(GitHostConnectionListComponent);
  fixture.componentRef.setInput('gitHostConnectionOwner', project);
  fixture.componentRef.setInput('access', access);
  for (const [name, value] of Object.entries(inputs)) fixture.componentRef.setInput(name, value);
  fixture.detectChanges();
  const el = fixture.nativeElement as HTMLElement;
  return { fixture, el, component: fixture.componentInstance, notify, confirm, list };
}

function rows(el: HTMLElement, testId: string): HTMLElement[] {
  return Array.from(el.querySelectorAll<HTMLElement>(`[data-testid="${testId}"]`));
}

describe('GitHostConnectionListComponent', () => {
  it('approves a waiting GitHub App installation from the row of an admin', () => {
    const waiting: GitHostConnectionSummary = {
      ...own, name: 'github-acme', git_host_type: 'github', github_installation_id: 77, pending_approval: true,
    };
    const create = vi.fn(() => of(full));
    const { el, list } = render(writable, [waiting], { create });
    expect(rows(el, 'waiting-for-approval')).toHaveLength(1);
    rows(el, 'approve-connection')[0].click();
    expect(create).toHaveBeenCalledWith(project, { name: 'github-acme', git_host_type: 'github', installation_id: 77 });
    expect(list).toHaveBeenCalledTimes(2);
    TestBed.resetTestingModule();
    expect(rows(render(writable, [own]).el, 'waiting-for-approval')).toHaveLength(0);
  });

  describe('OAuth2 sign-in of a declared connection', () => {
    const managedProject: AccessState = { managed: true, canEdit: true, canTrigger: true };
    const declared: GitHostConnectionSummary = { ...own, managed: true, oauth2_sign_in: true };
    const forgejoApp: GiteaOAuthAppConfig = { git_host_type: 'forgejo', instance_base_url: 'https://forgejo.example.com/' };
    const renderDeclared = (connection: GitHostConnectionSummary, app: GiteaOAuthAppConfig | null, access = managedProject) =>
      render(access, [connection], {}, {}, [], app).el;

    it('offers sign-in on a managed project while the connection waits for its token', () => {
      const el = renderDeclared(declared, forgejoApp);
      expect(rows(el, 'waiting-for-sign-in')).toHaveLength(1);
      expect(rows(el, 'connection-sign-in')).toHaveLength(1);
    });

    it('drops the waiting hint once sign-in stored a renewable token', () => {
      const el = renderDeclared({ ...declared, access_token_refreshes_automatically: true }, forgejoApp);
      expect(rows(el, 'waiting-for-sign-in')).toHaveLength(0);
      expect(rows(el, 'connection-sign-in')).toHaveLength(1);
    });

    it('hides sign-in when the OAuth2 application serves another host or the user cannot manage integrations', () => {
      expect(rows(renderDeclared(declared, { ...forgejoApp, instance_base_url: 'https://codeberg.org' }), 'connection-sign-in')).toHaveLength(0);
      TestBed.resetTestingModule();
      expect(rows(renderDeclared(declared, forgejoApp, readOnly), 'connection-sign-in')).toHaveLength(0);
      TestBed.resetTestingModule();
      expect(rows(renderDeclared({ ...declared, oauth2_sign_in: false }, forgejoApp), 'connection-sign-in')).toHaveLength(0);
    });
  });

  const installation: GitHostConnectionSummary = {
    ...own,
    id: 'c3',
    name: 'github-acme',
    display_name: 'GitHub',
    git_host_type: 'github',
    account_login: 'acme',
    github_installation_id: 42,
  };

  it('shows only the connections of the selected type of git host', () => {
    const { el } = render(writable, [own, installation], {}, { gitHostTypes: ['github'] });
    const names = Array.from(el.querySelectorAll('.connection-row')).map((row) => row.textContent);
    expect(names).toHaveLength(1);
    expect(names[0]).toContain('acme');
  });

  it('shows nothing for an empty list with no empty-state placeholder', () => {
    const { el } = render(writable, [own], {}, { gitHostTypes: ['github'], showsEmptyState: false });
    expect(el.querySelector('gr-empty-state')).toBeNull();
    expect(el.querySelector('.connection-row')).toBeNull();
  });

  it('marks the connection shown on request and reloads the list', () => {
    const { fixture, el, component, list } = render(writable, [own, installation]);
    component.showConnection('c3');
    fixture.detectChanges();
    expect(list).toHaveBeenCalledTimes(2);
    expect(el.querySelector('#connection-c3')?.classList).toContain('connection-row-linked');
  });

  it('lists own connections first and shows the owner of inherited connections without actions', () => {
    const { el, list } = render(writable, [inherited, own]);
    expect(list).toHaveBeenCalledWith(project);
    const all = Array.from(el.querySelectorAll<HTMLElement>('.connection-row'));
    expect(all.map((row) => row.dataset['testid'])).toEqual(['own-connection', 'inherited-connection']);
    expect(all[1].textContent).toContain('Team platform');
    expect(all[1].querySelector('.connection-actions button')).toBeNull();
    expect(el.querySelectorAll('h2').length).toBe(0);
  });

  it('shows connection health in one line', () => {
    const healthy: GitHostConnectionSummary = {
      ...own,
      access_token_refreshes_automatically: true,
      refused_signature_count: 3,
      task_count: 2,
      last_delivery: { id: 'd1', created_at: '2026-01-01T00:00:00Z', result: 'queued', queued: 1, status_code: 200 } as never,
    };
    const healthLine = render(writable, [healthy]).el.querySelector('[data-testid="connection-health"]')!;
    const health = healthLine.textContent!;
    expect(healthLine.querySelector('time.connection-delivery-time')?.getAttribute('datetime')).toBe('2026-01-01T00:00:00Z');
    expect(health).toContain('Queued 1 evaluation');
    expect(health).toContain('Automatic token renewal');
    expect(health).toContain('3 refused signatures');
    expect(health).toContain('2 tasks');
  });

  it('shows a refused signature newer than the last delivery as the latest event', () => {
    const refusedLast: GitHostConnectionSummary = {
      ...own,
      refused_signature_count: 2,
      last_refused_signature_at: '2026-01-02T00:00:00Z',
      last_delivery: { id: 'd1', created_at: '2026-01-01T00:00:00Z', result: 'queued', queued: 1, status_code: 200 } as never,
    };
    const healthLine = render(writable, [refusedLast]).el.querySelector('[data-testid="connection-health"]')!;
    expect(healthLine.textContent).toContain('Refused delivery with invalid signature');
    expect(healthLine.textContent).not.toContain('Queued 1 evaluation');
    expect(healthLine.textContent).not.toContain('2 refused signatures');
    expect(healthLine.querySelectorAll('gr-badge[severity="warning"]').length).toBe(0);
    expect(healthLine.querySelector('time.connection-delivery-time')?.getAttribute('datetime')).toBe('2026-01-02T00:00:00Z');
  });

  it("Show refused signatures instead of 'No events yet'", () => {
    const health = render(writable, [{ ...own, refused_signature_count: 1, last_refused_signature_at: '2026-01-02T00:00:00Z' }]).el
      .querySelector('[data-testid="connection-health"]')!.textContent!;
    expect(health).toContain('Refused delivery with invalid signature');
    expect(health).not.toContain('No events yet');
  });

  it('names a single refused signature in the singular', () => {
    const health = render(writable, [{ ...own, refused_signature_count: 1 }]).el
      .querySelector('[data-testid="connection-health"]')!.textContent!;
    expect(health).toContain('1 refused signature');
    expect(health).not.toContain('1 refused signatures');
  });

  it('shows the connection tasks, each with a link to its Repository page', () => {
    const listTasks = vi.fn(() => of([{ id: 't1', project: 'acme', name: 'app', display_name: 'App', repository: 'r', report_status: true }]));
    const { fixture, el } = render(writable, [{ ...own, task_count: 1 }], { listTasks });
    el.querySelector<HTMLButtonElement>('[data-testid="connection-tasks"]')!.click();
    fixture.detectChanges();
    expect(listTasks).toHaveBeenCalledWith(project, 'c1');
    expect(el.querySelector('[data-testid="connection-task-list"] a')?.getAttribute('href')).toBe('/project/acme/task/app/repository');
  });

  it('offers a new connection only in the empty state', () => {
    expect(rows(render(writable, []).el, 'new-connection')).toHaveLength(1);
    TestBed.resetTestingModule();
    expect(rows(render(writable, [inherited]).el, 'new-connection')).toHaveLength(0);
  });

  it('tests the connection and reports the result in a toast', () => {
    const test = vi.fn(() => of({ success: true, account: 'ci-bot' }));
    const { el, component, notify } = render(writable, [own], { test });
    el.querySelector<HTMLButtonElement>('[aria-label="Actions for Forgejo"]')!.click();
    component.menuItems().find((item) => item.label === 'Test')!.command!();
    expect(test).toHaveBeenCalledWith(project, 'c1');
    expect(notify.success).toHaveBeenCalledWith('Forgejo: Signed in as ci-bot');
  });

  it('opens the edit dialog with the full connection info', () => {
    const get = vi.fn(() => of(full));
    const { el } = render(writable, [own], { get });
    el.querySelector<HTMLButtonElement>('[aria-label="Edit Forgejo"]')!.click();
    expect(get).toHaveBeenCalledWith(project, 'c1');
  });

  it('deletes the connection from the actions menu after confirmation', () => {
    const remove = vi.fn(() => of(true));
    const { fixture, el, component, confirm } = render(writable, [own], { delete: remove });
    component.remove(own);
    fixture.detectChanges();
    expect(confirm).toHaveBeenCalled();
    expect(remove).toHaveBeenCalledWith(project, 'c1');
    expect(rows(el, 'own-connection')).toHaveLength(0);
    expect(el.querySelector('[aria-label="Actions for Forgejo"]')).toBeNull();
  });

  it("hides edit and action menu from members who can't manage connections", () => {
    const { el } = render(readOnly, [own]);
    expect(el.querySelector('[aria-label="Edit Forgejo"]')).toBeNull();
    expect(el.querySelector('[aria-label="Actions for Forgejo"]')).toBeNull();
    expect(el.querySelector('[aria-label="Deliveries of Forgejo"]')).not.toBeNull();
  });

  it('tests a connection from a GitHub App but never edits that connection', () => {
    const { el } = render(writable, [{ ...own, git_host_type: 'github', display_name: 'GitHub' }]);
    expect(el.querySelector('[aria-label="Actions for GitHub"]')).not.toBeNull();
    expect(el.querySelector('[aria-label="Edit GitHub"]')).toBeNull();
  });

  it('tests and views connections in declarative state with no edit or delete', () => {
    const { el, component } = render(writable, [{ ...own, managed: true }]);
    expect(el.querySelector('[aria-label="Edit Forgejo"]')).toBeNull();
    expect(el.querySelector('[aria-label="View Forgejo"]')).not.toBeNull();
    el.querySelector<HTMLButtonElement>('[aria-label="Actions for Forgejo"]')!.click();
    expect(component.menuItems().map((item) => item.label)).toEqual(['Test']);
  });

  it('gives the event name of the last delivery a badge for the delivery outcome', () => {
    const failed = {
      ...own,
      last_delivery: { id: 'd1', created_at: '2026-01-01T00:00:00Z', event: 'push', result: 'queued', queued: 1, status_code: 500 } as never,
    };
    const badge = render(writable, [failed]).el.querySelector('[data-testid="connection-health"] gr-badge');
    expect(badge?.textContent?.trim()).toBe('push');
    expect(badge?.querySelector('.badge')?.classList).toContain('is-danger');
  });

  it('shows the opened task list right below the task toggle', () => {
    const listTasks = vi.fn(() => of([]));
    const { fixture, el } = render(writable, [{ ...own, task_count: 1 }], { listTasks });
    el.querySelector<HTMLButtonElement>('[data-testid="connection-tasks"]')!.click();
    fixture.detectChanges();
    const list = el.querySelector('[data-testid="connection-task-list"]')!;
    expect(list.parentElement?.classList).toContain('connection-summary');
    expect(list.previousElementSibling?.getAttribute('data-testid')).toBe('connection-health');
  });

  it('copies the Webhook URL from the action menu and shows that URL only in the delivery panel', () => {
    const withUrl = { ...own, webhook_url: 'https://ci.example.com/hooks/c1' };
    const { fixture, el, component, notify } = render(readOnly, [withUrl]);
    expect(el.querySelector('gr-copy-field')).toBeNull();
    el.querySelector<HTMLButtonElement>('[aria-label="Actions for Forgejo"]')!.click();
    expect(component.menuItems().map((item) => item.label)).toEqual(['Copy webhook URL']);
    component.menuItems()[0].command!();
    expect(notify.copyToClipboard).toHaveBeenCalledWith('https://ci.example.com/hooks/c1', 'webhook URL');
    el.querySelector<HTMLButtonElement>('[aria-label="Deliveries of Forgejo"]')!.click();
    fixture.detectChanges();
    const field = el.querySelector('gr-copy-field');
    expect(field).not.toBeNull();
    expect(field!.nextElementSibling?.tagName.toLowerCase()).toBe('app-incoming-deliveries');
  });

  it('offers no webhook URL for a GitHub App connection', () => {
    const { el } = render(readOnly, [{ ...own, git_host_type: 'github', display_name: 'GitHub', webhook_url: 'https://ci.example.com/hooks/c1' }]);
    expect(el.querySelector('[aria-label="Actions for GitHub"]')).toBeNull();
  });

  it('shows the banner for the OAuth result only on project pages', () => {
    expect(render().el.querySelector('app-git-host-oauth-return-banner')).not.toBeNull();
  });

  it('reloads the connection list once and shows the new connection after the OAuth return completes', () => {
    const navigate = vi.spyOn(Router.prototype, 'navigate').mockResolvedValue(true);
    TestBed.overrideProvider(ActivatedRoute, { useValue: { snapshot: { queryParamMap: convertToParamMap({ code: 'code-1', state: 'state-1' }) } } });
    const complete = new Subject<CompletedGitHostOAuthConnection>();
    TestBed.overrideProvider(ApiService, { useValue: { post: vi.fn(() => complete) } });
    const codeberg = { ...own, id: 'c4', name: 'codeberg', display_name: 'Codeberg' };
    const list = vi.fn().mockReturnValueOnce(of([own])).mockReturnValueOnce(of([own, codeberg]));
    const { fixture, el } = render(writable, [], { list });
    expect(list).toHaveBeenCalledTimes(1);
    complete.next({ name: 'codeberg', webhooks_installed: 0 });
    complete.complete();
    fixture.detectChanges();
    expect(list).toHaveBeenCalledTimes(2);
    expect(el.querySelector('#connection-c4')?.textContent).toContain('Codeberg');
    navigate.mockRestore();
  });

  it('does not reload the list and shows the server refusal text when the oauth complete request is refused', () => {
    const navigate = vi.spyOn(Router.prototype, 'navigate').mockResolvedValue(true);
    TestBed.overrideProvider(ActivatedRoute, { useValue: { snapshot: { queryParamMap: convertToParamMap({ code: 'code-1', state: 'state-1' }) } } });
    const refusal = 'The connection attempt was not started in this browser session.';
    TestBed.overrideProvider(ApiService, { useValue: { post: vi.fn(() => throwError(() => new ApiError(refusal, 400))) } });
    const { fixture, el, list } = render(writable, [own]);
    fixture.detectChanges();
    expect(list).toHaveBeenCalledTimes(1);
    expect(el.querySelector('[data-testid="oauth-outcome-banner"]')?.textContent).toContain(refusal);
    navigate.mockRestore();
  });

  it('shows the repository grants of a team connection to a team Admin', () => {
    const getGitHostConnectionRepositoryGrants = vi.fn(() => of([]));
    const { fixture, el } = render(writable, [teamAdminManagedGitHostConnectionSummary], { getGitHostConnectionRepositoryGrants }, { gitHostConnectionOwner: teamGitHostConnectionOwner });
    el.querySelector<HTMLButtonElement>('[data-testid="toggle-repository-grants"]')!.click();
    fixture.detectChanges();
    expect(getGitHostConnectionRepositoryGrants).toHaveBeenCalledWith(teamGitHostConnectionOwner, 'c3');
    expect(el.querySelector('app-repository-grants')).not.toBeNull();
  });

  it('Keep grants panel closed for non-Admin team members and send no request on a panel toggle in code.', () => {
    const getGitHostConnectionRepositoryGrants = vi.fn(() => of([]));
    const teamConnectionForMemberWithoutManagePermission = { ...teamAdminManagedGitHostConnectionSummary, can_manage: false };
    const { fixture, el, component } = render(
      readOnly,
      [teamConnectionForMemberWithoutManagePermission],
      { getGitHostConnectionRepositoryGrants },
      { gitHostConnectionOwner: teamGitHostConnectionOwner },
    );
    expect(rows(el, 'own-connection')).toHaveLength(1);
    expect(el.querySelector('[data-testid="toggle-repository-grants"]')).toBeNull();
    component.toggleRepositoryGrantsVisibility(teamConnectionForMemberWithoutManagePermission);
    fixture.detectChanges();
    expect(el.querySelector('app-repository-grants')).toBeNull();
    expect(getGitHostConnectionRepositoryGrants).not.toHaveBeenCalled();
  });

  describe('project for new flake repositories', () => {
    const projectSummaries = [
      { name: 'web', display_name: 'Web', managed: false, permissions: ['createTask'] },
      { name: 'docs', display_name: 'Docs', managed: false, permissions: ['view'] },
      { name: 'infra', display_name: 'Infra', managed: true, permissions: ['createTask'] },
    ];

    it('offers Off and the projects the admin can create tasks in, only on a GitHub App connection', () => {
      const { el, component } = render(writable, [own, installation], {}, {}, projectSummaries);
      expect(rows(el, 'auto-add-project')).toHaveLength(1);
      expect(component.getAutoAddProjectOptions(installation)).toEqual([
        { label: 'Off', value: null },
        { label: 'Web', value: 'web' },
      ]);
      expect(component.getAutoAddProjectOptions({ ...installation, auto_add_project: 'docs' }).map((option) => option['value'])).toEqual([
        null,
        'web',
        'docs',
      ]);
    });

    it('saves the chosen project and turns the setting off again', () => {
      const patch = vi.fn(() => of(full));
      const { component, notify } = render(writable, [installation], { patch }, {}, projectSummaries);
      component.setAutoAddProject(installation, 'web');
      const saved = component.connections()[0];
      component.setAutoAddProject(saved, null);
      expect(patch.mock.calls).toEqual([
        [project, 'c3', { auto_add_project: 'web' }],
        [project, 'c3', { auto_add_project: null }],
      ]);
      expect(component.connections()[0].auto_add_project).toBeNull();
      expect(notify.success).toHaveBeenCalledTimes(2);
    });

    describe('settings of added tasks', () => {
      const defaults: AutoAddedTaskDefaults = {
        wildcard: ['packages.*.*', 'checks.*.*'],
        report_status: true,
        triggers: [{ type: 'reporter_push', branches: ['main'] }, { type: 'time', cron: '0 0 3 * * *' }],
      };
      const addingInstallation = { ...installation, auto_add_project: 'web', auto_add_task_defaults: defaults };

      it('shows the settings only while a project is chosen', () => {
        const { el } = render(writable, [installation, { ...addingInstallation, id: 'c4' }], {}, {}, projectSummaries);
        expect(rows(el, 'toggle-auto-add-task-settings')).toHaveLength(1);
      });

      it('fills the form from the defaults and saves the list, keeping other triggers', () => {
        const patch = vi.fn(() => of({ ...full, auto_add_task_defaults: defaults }));
        const { component, fixture, el } = render(writable, [addingInstallation], { patch }, {}, projectSummaries);
        component.toggleTaskSettings(addingInstallation);
        fixture.detectChanges();
        expect(rows(el, 'auto-add-task-settings')).toHaveLength(1);
        expect(component.autoAddTaskDefaultsFormValues).toEqual({ wildcard: 'packages.*.*,checks.*.*', reportStatus: true, push: true, pullRequest: false });
        component.autoAddTaskDefaultsFormValues = { wildcard: 'checks.*.*, devShells.*.*', reportStatus: false, push: true, pullRequest: true };
        component.patchAddedTaskSettings(addingInstallation);
        expect(patch).toHaveBeenCalledWith(project, 'c3', {
          auto_add_task_defaults: {
            wildcard: ['checks.*.*', 'devShells.*.*'],
            report_status: false,
            triggers: [{ type: 'reporter_push', branches: ['main'] }, { type: 'reporter_pull_request' }, { type: 'time', cron: '0 0 3 * * *' }],
          },
        });
        expect(component.openAutoAddTaskDefaultsConnectionId()).toBeNull();
      });

      it('sends nothing while the wildcard is invalid', () => {
        const patch = vi.fn(() => of(full));
        const { component } = render(writable, [addingInstallation], { patch }, {}, projectSummaries);
        component.toggleTaskSettings(addingInstallation);
        component.autoAddTaskDefaultsFormValues = { ...component.autoAddTaskDefaultsFormValues, wildcard: '' };
        component.patchAddedTaskSettings(addingInstallation);
        expect(component.wildcardErrorMessage).toBe('Enter a wildcard.');
        expect(patch).not.toHaveBeenCalled();
      });

      it('shows an inline error and sends nothing once push and pull request are both unchecked', () => {
        const patch = vi.fn(() => of(full));
        const pushOnly = { ...defaults, triggers: [{ type: 'reporter_push' as const }] };
        const connection = { ...addingInstallation, auto_add_task_defaults: pushOnly };
        const { component, fixture, el } = render(writable, [connection], { patch }, {}, projectSummaries);
        component.toggleTaskSettings(connection);
        component.autoAddTaskDefaultsFormValues = { ...component.autoAddTaskDefaultsFormValues, push: false, pullRequest: false };
        fixture.detectChanges();
        expect(el.querySelector('[data-testid="auto-add-task-settings"]')?.textContent).toContain('Choose pushes, pull requests or both.');
        expect(el.querySelector<HTMLButtonElement>('[data-testid="save-auto-add-task-settings"]')?.disabled).toBe(true);
        component.patchAddedTaskSettings(connection);
        expect(patch).not.toHaveBeenCalled();
        expect(component.noTriggerErrorMessage(defaults)).toBeNull();
      });
    });

    it('offers no project select to members who cannot manage the connection', () => {
      const { el } = render(readOnly, [installation], {}, {}, projectSummaries);
      expect(rows(el, 'auto-add-project')).toHaveLength(0);
    });
  });

  it('offers no repository grants for a project connection', () => {
    const { el } = render();
    expect(el.querySelector('[data-testid="toggle-repository-grants"]')).toBeNull();
  });
});
