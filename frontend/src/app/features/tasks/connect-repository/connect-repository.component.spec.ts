/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, Router, convertToParamMap, provideRouter } from '@angular/router';
import { Observable, Subject, of, throwError } from 'rxjs';
import { TasksService } from '@core/services/tasks.service';
import { ProjectsService } from '@core/services/projects.service';
import { TeamsService } from '@core/services/teams.service';
import { TriggersService } from '@core/services/triggers.service';
import { ConfigService } from '@core/services/config.service';
import { AuthService } from '@core/services/auth.service';
import { ApiError } from '@core/services/api.service';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import type { GitHostConnectionSummary } from '@core/models';
import { taskRepositoryStatusRepositoryReadableWithoutGitHostConnection } from '../task-repository/task-repository-status-check-test-fixtures.testing';
import {
  readConnectRepositoryWizardInputFromSessionStorage,
  saveProjectWizardDraftToSessionStorage,
} from '@shared/git-host-connections/connect-repository-wizard-unfinished-input-session-storage';
import { ConnectRepositoryComponent, buildTaskCreationTriggersFromWizardChoices } from './connect-repository.component';

const pushSuggestion = { type: 'reporter_push' as const };
const pullRequestSuggestion = { type: 'reporter_pull_request' as const };
const WIZARD = { repository: '' };

function render(query: Record<string, string>, tasks: object, projects: object = {}, permissions: string[] = ['createTask', 'editTask'], suggestions: unknown[] = [pushSuggestion, pullRequestSuggestion], connections: GitHostConnectionSummary[] = [], listConnections: () => Observable<GitHostConnectionSummary[]> = () => of(connections), config: object = {}, superuser = false, enableNixChannels = false) {
  const data = { projectAccess: { project: { managed: false, permissions, enable_nix_channels: enableNixChannels } } };
  TestBed.configureTestingModule({
    imports: [ConnectRepositoryComponent],
    providers: [
      provideRouter([]),
      {
        provide: ActivatedRoute,
        useValue: {
          data: of(data),
          queryParamMap: of(convertToParamMap(query)),
          snapshot: { data, paramMap: convertToParamMap({ project: 'acme' }), queryParamMap: convertToParamMap(query) },
        },
      },
      { provide: TasksService, useValue: { checkTaskNameAvailable: () => of(true), testRepositoryCloneAccess: () => of('abc123'), ...tasks } },
      { provide: ProjectsService, useValue: { getProject: () => of({ display_name: 'Acme' }), getSSHKey: () => of('ssh-ed25519 AAAA'), ...projects } },
      { provide: TeamsService, useValue: {} },
      { provide: GitHostConnectionsApi, useValue: { list: listConnections, approveGitHubAppInstallation: () => throwError(() => new ApiError('not found', 404)) } },
      { provide: ConfigService, useValue: { execEnabled: false, ...config } },
      { provide: AuthService, useValue: { user: () => ({ superuser }) } },
      { provide: TriggersService, useValue: { getSuggestedPushAndPullRequestTriggerConfigs: vi.fn(() => of(suggestions)) } },
    ],
  });
  const fixture = TestBed.createComponent(ConnectRepositoryComponent);
  fixture.detectChanges();
  return fixture;
}

describe('ConnectRepositoryComponent', () => {
  afterEach(() => sessionStorage.clear());

  it('leads with the repository URL alone and opens all task options with the URL from the link', () => {
    const quick = render({}, {}).nativeElement as HTMLElement;
    expect(quick.querySelector('app-add-repository #add-repository-url')).not.toBeNull();
    expect(quick.querySelector('#connect-repo')).toBeNull();
    expect(quick.querySelector('.connect-steps')).toBeNull();
    TestBed.resetTestingModule();
    const fixture = render({ repository: 'https://github.com/acme/app' }, {});
    expect(fixture.componentInstance.form).toEqual(expect.objectContaining({ repository: 'https://github.com/acme/app', name: 'app' }));
    expect((fixture.nativeElement as HTMLElement).querySelector('#connect-repo')).not.toBeNull();
  });

  it('creates nothing before the last step, skips the steps without a decision and creates the task with exactly the chosen triggers', () => {
    const createTask = vi.fn(() => of({ id: 't1', name: 'my-app-1', url: '' }));
    const testRepositoryCloneAccess = vi.fn(() => of('abc123'));
    const getRepository = vi.fn(() => of({ repository: 'ssh://git@forgejo.example.com/acme/my-app.git', chain: taskRepositoryStatusRepositoryReadableWithoutGitHostConnection }));
    const fixture = render(WIZARD, { createTask, testRepositoryCloneAccess, getRepository });
    const comp = fixture.componentInstance;
    comp.repositoryChanged('ssh://git@forgejo.example.com/acme/my-app.git');
    expect(comp.form.display_name).toBe('my-app');
    expect(comp.form.name).toBe('my-app');
    comp.form.branch = 'release';
    comp.continueFromRepository();
    expect(testRepositoryCloneAccess).toHaveBeenCalledWith('acme', 'ssh://git@forgejo.example.com/acme/my-app.git');
    expect(comp.deployKey()).toBe('ssh-ed25519 AAAA');
    expect(comp.step()).toBe('triggers');
    expect(comp.steps().map((s) => s.label)).toEqual(['Repository', 'Triggers and Settings']);
    fixture.detectChanges();
    expect(createTask).not.toHaveBeenCalled();

    const el = fixture.nativeElement as HTMLElement;
    expect(el.textContent).toContain('Build pushes from ssh://git@forgejo.example.com/acme/my-app.git');
    expect(comp.suggestions().every((choice) => !choice.selected)).toBe(true);
    comp.toggleSuggestion(0, true);
    comp.form.cron = '0 2 * * *';
    comp.createTaskWithTriggersAndOpenTask();
    expect(createTask).toHaveBeenCalledWith('acme', expect.objectContaining({
      name: 'my-app',
      repository: 'ssh://git@forgejo.example.com/acme/my-app.git',
      exec_enabled: false,
      triggers: [
        { type: 'polling', interval_secs: 300, branch: 'release' },
        { type: 'reporter_push', branches: ['release'] },
        { type: 'time', cron: '0 2 * * *', branch: 'release' },
      ],
    }));
    expect(createTask).toHaveBeenCalledWith('acme', expect.not.objectContaining({ git_host_connection: expect.anything() }));
    expect(getRepository).toHaveBeenCalledWith('acme', 'my-app-1');
    fixture.detectChanges();
    expect(el.querySelector('app-task-repository-status-check-summary')).not.toBeNull();
    expect(el.querySelector('[data-testid="open-task"]')?.getAttribute('href')).toBe('/project/acme/task/my-app-1');
  });

  it('builds an empty trigger list when every choice is off', () => {
    expect(buildTaskCreationTriggersFromWizardChoices({ branch: '', polling: false, nix_channel_polling: false, cron: ' ', suggestions: [{ config: pushSuggestion, selected: false }] })).toEqual([]);
    expect(buildTaskCreationTriggersFromWizardChoices({ branch: '', polling: true, nix_channel_polling: false, cron: '', suggestions: [{ config: pullRequestSuggestion, selected: true }] })).toEqual([
      { type: 'polling', interval_secs: 300, branch: null },
      pullRequestSuggestion,
    ]);
  });

  it('adds an hourly Nix channel trigger for the chosen branch', () => {
    expect(buildTaskCreationTriggersFromWizardChoices({ branch: 'main', polling: false, nix_channel_polling: true, cron: '', suggestions: [] })).toEqual([
      { type: 'nix_channel_polling', interval_secs: 3600, branch: 'main' },
    ]);
  });

  describe('task kind', () => {
    const renderWithNixChannels = (enabled: boolean, createTask = vi.fn(() => of({ id: 't1', name: 'my-app', url: '' }))) => {
      const fixture = render(WIZARD, { createTask, getRepository: () => of({ repository: '', chain: taskRepositoryStatusRepositoryReadableWithoutGitHostConnection }) }, {}, undefined, undefined, undefined, undefined, {}, false, enabled);
      return { fixture, createTask, el: fixture.nativeElement as HTMLElement };
    };
    const fillRepository = (fixture: ReturnType<typeof render>) => fixture.componentInstance.repositoryChanged('https://git.example.com/acme/my-app.git');

    it('looks as before and sends no kind while the project has Nix channels off', () => {
      const { fixture, createTask, el } = renderWithNixChannels(false);
      expect(el.querySelector('[data-testid="connect-task-kind"]')).toBeNull();
      expect(el.querySelector('[data-testid="legacy-packages-wildcard-hint"]')).toBeNull();
      fillRepository(fixture);
      fixture.componentInstance.createTaskWithTriggersAndOpenTask();
      expect(createTask).toHaveBeenCalledWith('acme', expect.not.objectContaining({ kind: expect.anything() }));
    });

    const kindOption = (el: HTMLElement, label: string) =>
      Array.from(el.querySelectorAll<HTMLButtonElement>('[data-testid="connect-task-kind"] [role="radio"]')).find((b) => b.textContent?.trim() === label);

    it('preselects Build only and offers the legacyPackages and hydraJobs wildcard hint with Nix channels on', async () => {
      const { fixture, el } = renderWithNixChannels(true);
      await fixture.whenStable();
      fixture.detectChanges();
      expect(fixture.componentInstance.form.kind).toBe('build_only');
      const selected = el.querySelector('[data-testid="connect-task-kind"] [aria-checked="true"]');
      expect(selected?.textContent?.trim()).toBe('Build only');
      expect(el.querySelector('#connect-channel-branch')).toBeNull();
      const hint = el.querySelector('[data-testid="legacy-packages-wildcard-hint"]')?.textContent;
      expect(hint).toContain('legacyPackages.x86_64-linux.*');
      expect(hint).toContain('hydraJobs.x86_64-linux.**');
    });

    it('asks for the channel branch of a channel task and sends kind and branch', async () => {
      const { fixture, createTask, el } = renderWithNixChannels(true);
      const comp = fixture.componentInstance;
      fillRepository(fixture);
      kindOption(el, 'Build and publish channel')?.click();
      fixture.detectChanges();
      await fixture.whenStable();
      expect(comp.form.kind).toBe('build_and_publish_channel');
      expect(el.querySelector('#connect-channel-branch')).not.toBeNull();
      comp.continueFromRepository();
      expect(comp.step()).toBe('repository');
      expect(comp.channelBranchError).toBe('Enter the branch for the channel.');
      comp.form.channel_branch = ' stable ';
      comp.continueFromRepository();
      expect(comp.step()).not.toBe('repository');
      comp.createTaskWithTriggersAndOpenTask();
      expect(createTask).toHaveBeenCalledWith('acme', expect.objectContaining({ kind: 'build_and_publish_channel', channel_branch: 'stable' }));
    });

    it('fills the channel branch from the branch until the user edits it', async () => {
      const { fixture, el } = renderWithNixChannels(true);
      const comp = fixture.componentInstance;
      kindOption(el, 'Build and publish channel')?.click();
      fixture.detectChanges();
      await fixture.whenStable();
      const type = async (selector: string, value: string) => {
        const input = el.querySelector<HTMLInputElement>(selector)!;
        input.value = value;
        input.dispatchEvent(new Event('input'));
        fixture.detectChanges();
        await fixture.whenStable();
      };
      await type('#connect-branch', ' release ');
      expect(comp.form.channel_branch).toBe('release');
      await type('#connect-channel-branch', 'stable');
      await type('#connect-branch', 'dev');
      expect(comp.form.channel_branch).toBe('stable');
    });
  });

  it('tests access on its own, offers a new test only after a failure and still lets the user continue', () => {
    const result = new Subject<string>();
    const fixture = render(WIZARD, { testRepositoryCloneAccess: () => result });
    const comp = fixture.componentInstance;
    const el = fixture.nativeElement as HTMLElement;
    comp.repositoryChanged('ssh://git@forgejo.example.com/acme/app.git');
    comp.continueFromRepository();
    fixture.detectChanges();
    expect(comp.step()).toBe('access');
    expect(el.querySelector('[data-testid="access-testing"]')).not.toBeNull();
    expect(el.querySelector('[data-testid="test-access-again"]')).toBeNull();
    result.error(new ApiError('Permission denied (publickey)', 400));
    fixture.detectChanges();
    expect(el.querySelector('[role="alert"]')?.textContent).toContain('Permission denied (publickey)');
    expect(el.querySelector('[data-testid="test-access-again"]')).not.toBeNull();
    comp.back();
    expect(comp.step()).toBe('repository');
    comp.continueFromRepository();
    comp.continueToTriggers();
    expect(comp.step()).toBe('triggers');
  });

  it('needs no deploy key for HTTPS repositories', () => {
    const getSSHKey = vi.fn(() => of('ssh-ed25519 AAAA'));
    const fixture = render(WIZARD, {}, { getSSHKey });
    const comp = fixture.componentInstance;
    comp.repositoryChanged('https://forgejo.example.com/acme/app');
    comp.continueFromRepository();
    comp.continueFromGitHost();
    fixture.detectChanges();
    expect(getSSHKey).not.toHaveBeenCalled();
    expect((fixture.nativeElement as HTMLElement).textContent).not.toContain('Deploy key');
  });

  it('refuses a cron schedule with the wrong number of fields', () => {
    const createTask = vi.fn(() => of({ id: 't1', name: 'app', url: '' }));
    const comp = render(WIZARD, { createTask }).componentInstance;
    comp.repositoryChanged('https://forgejo.example.com/acme/app');
    comp.continueFromRepository();
    comp.continueToTriggers();
    comp.form.cron = '0 2 *';
    comp.createTaskWithTriggersAndOpenTask();
    expect(comp.cronError).toContain('Enter 5, 6, or 7 cron fields');
    expect(createTask).not.toHaveBeenCalled();
  });

  it('follows later URL edits until the user names the task', () => {
    const comp = render(WIZARD, {}).componentInstance;
    comp.repositoryChanged('file:///etc');
    expect(comp.form.display_name).toBe('');
    comp.repositoryChanged('git://gradient.local/states');
    expect(comp.form.name).toBe('states');
    comp.form.display_name = 'My States';
    comp.repositoryChanged('git://gradient.local/other');
    expect(comp.form.display_name).toBe('My States');
    expect(comp.form.name).toBe('states');
  });

  it('refuses an invalid wildcard before the next step', () => {
    const comp = render(WIZARD, {}).componentInstance;
    comp.repositoryChanged('ssh://git@forgejo.example.com/acme/my-app.git');
    comp.form.wildcard = 'packages.#';
    comp.continueFromRepository();
    expect(comp.wildcardError).toContain('#');
    expect(comp.step()).toBe('repository');
  });

  it('stays on the last step and shows the reason when creating fails', () => {
    const fixture = render(WIZARD, { createTask: () => throwError(() => new ApiError('Task name taken', 409)) });
    const comp = fixture.componentInstance;
    comp.repositoryChanged('https://forgejo.example.com/acme/app');
    comp.continueFromRepository();
    comp.continueToTriggers();
    comp.createTaskWithTriggersAndOpenTask();
    fixture.detectChanges();
    expect(comp.step()).toBe('triggers');
    expect(comp.createError()).toBe('Task name taken');
    expect((fixture.nativeElement as HTMLElement).textContent).toContain('Task name taken');
  });

  it('marks the empty display name and name fields on submit', () => {
    const fixture = render(WIZARD, {});
    fixture.componentInstance.continueFromRepository();
    fixture.detectChanges();
    const errors = Array.from((fixture.nativeElement as HTMLElement).querySelectorAll('.field-error')).map((e) => e.textContent?.trim());
    expect(errors).toEqual(['Enter the repository URL.', 'Enter a display name.', 'Enter a name.']);
    expect(fixture.componentInstance.step()).toBe('repository');
  });

  it('shows the no-access state instead of any form to a role that cannot create tasks', () => {
    const el = render({}, {}, {}, ['viewProject']).nativeElement as HTMLElement;
    expect(el.querySelector('#connect-repo')).toBeNull();
    expect(el.querySelector('app-add-repository')).toBeNull();
    expect(el.querySelector('gr-load-state')?.textContent).toContain('Only the members with Write or Admin on this project can view this.');
  });

  it('tells a visitor of a public project who can connect a repository, without permission names', () => {
    const el = render(WIZARD, {}, {}, []).nativeElement as HTMLElement;
    expect(el.querySelector('gr-load-state')?.textContent).toContain('Only the members of this project can view this.');
    expect(el.querySelector('gr-load-state')?.textContent).not.toContain('permission');
  });

  it('preselects the only matching connection and sends that selection with the task', () => {
    const fits = { id: 'c1', name: 'forgejo', display_name: 'Forgejo', owner: { type: 'project', name: 'acme' }, git_host_type: 'forgejo',
      base_url: 'https://forgejo.example.com', repository_fit: { fits: true, can_be_selected: true } } as GitHostConnectionSummary;
    const other = { ...fits, id: 'c2', repository_fit: { fits: false, can_be_selected: false, reason: 'Other host' } };
    const createTask = vi.fn(() => of({ id: 't1', name: 'app', url: '' }));
    const fixture = render(WIZARD, { createTask, getRepository: () => of({ repository: 'r', chain: taskRepositoryStatusRepositoryReadableWithoutGitHostConnection }) }, {}, undefined, undefined, [fits, other]);
    const comp = fixture.componentInstance;
    comp.repositoryChanged('https://forgejo.example.com/acme/app');
    comp.continueFromRepository();
    expect(comp.connectionOptions().map((option) => option.value)).toEqual(['', 'c1']);
    expect(comp.selectedConnectionId()).toBe('c1');
    comp.createTaskWithTriggersAndOpenTask();
    expect(createTask).toHaveBeenCalledWith('acme', expect.objectContaining({ git_host_connection: 'c1' }));
  });

  it('does not offer or preselect connections on another host than the repository', () => {
    const forgejoConnectionOnDifferentHost = { id: 'c3', name: 'forge', display_name: 'Forge', owner: { type: 'project', name: 'acme' }, git_host_type: 'forgejo',
      base_url: 'https://other.example.com', repository_fit: { fits: false, can_be_selected: false, reason: 'Different host' } } as GitHostConnectionSummary;
    const fixture = render(WIZARD, {}, {}, undefined, undefined, [forgejoConnectionOnDifferentHost]);
    const comp = fixture.componentInstance;
    comp.repositoryChanged('https://forgejo.example.com/acme/app');
    comp.continueFromRepository();
    expect(comp.connectionOptions().map((option) => [option.value, option.label])).toEqual([['', 'No connection']]);
    expect(comp.selectedConnectionId()).toBeNull();
  });

  it('discards the connection list that a newer request replaced', () => {
    const requests = [new Subject<GitHostConnectionSummary[]>(), new Subject<GitHostConnectionSummary[]>()];
    const list = vi.fn(() => requests[list.mock.calls.length - 1]);
    const comp = render(WIZARD, {}, {}, undefined, undefined, [], list).componentInstance;
    comp.repositoryChanged('https://forgejo.example.com/acme/app');
    comp.continueFromRepository();
    comp.loadConnections();
    expect(requests[0].observed).toBe(false);
    requests[1].next([]);
    expect(comp.connections()).toEqual([]);
  });

  it('shows a failed connection list with a retry instead of an empty list', () => {
    const list = vi.fn(() => throwError(() => new Error('boom')));
    const fixture = render(WIZARD, {}, {}, undefined, undefined, [], list);
    fixture.componentInstance.repositoryChanged('https://forgejo.example.com/acme/app');
    fixture.componentInstance.continueFromRepository();
    fixture.detectChanges();
    const el = fixture.nativeElement as HTMLElement;
    expect(el.textContent).toContain('Failed to load git host connections');
    expect(el.querySelector('[data-testid="no-connection"]')).toBeNull();
    el.querySelector<HTMLButtonElement>('.gr-load-state__error button')!.click();
    expect(list).toHaveBeenCalledTimes(2);
  });

  it("shows which GitHub accounts don't have the app and offers a new connection for other hosts", () => {
    const github = render(WIZARD, {}, {}, ['createTask', 'manageIntegrations'], undefined, [], undefined, { githubAppEnabled: true, githubAppInstallUrl: 'https://github.com/apps/gradient-ci/installations/new' });
    github.componentInstance.repositoryChanged('https://github.com/acme/app');
    github.componentInstance.continueFromRepository();
    github.detectChanges();
    const githubEl = github.nativeElement as HTMLElement;
    expect(githubEl.querySelector('[data-testid="no-connection"]')?.textContent).toContain('acme has no GitHub App installed');
    expect(githubEl.querySelector('[data-testid="new-connection"]')).toBeNull();
    TestBed.resetTestingModule();
    const forgejo = render(WIZARD, {}, {}, ['createTask', 'manageIntegrations']);
    forgejo.componentInstance.repositoryChanged('https://forgejo.example.com/acme/app');
    forgejo.componentInstance.continueFromRepository();
    forgejo.detectChanges();
    expect((forgejo.nativeElement as HTMLElement).querySelector('[data-testid="new-connection"]')).not.toBeNull();
  });

  it('offers to allow an SSH host on the connection of a sibling host next to a new connection', () => {
    const gitea: GitHostConnectionSummary = {
      id: 'c1',
      owner: { type: 'project', name: 'acme' },
      name: 'gitea',
      display_name: 'Gitea',
      git_host_type: 'gitea',
      base_url: 'https://git.example.com',
      allowed_repository_hosts: ['ssh2.example.com'],
      receives_events: true,
      reports_status: true,
      can_manage: true,
      access_token_refreshes_automatically: false,
      refused_signature_count: 0,
      task_count: 0,
      repository_fit: { fits: false, can_be_selected: false, reason: 'Other host', missing_allowed_host: 'ssh.example.com' },
    };
    const list = vi.fn(() => of([gitea]));
    const fixture = render(WIZARD, {}, {}, ['createTask', 'manageIntegrations'], undefined, [], list);
    const patch = vi.fn(() => of({ ...gitea, allowed_repository_hosts: ['ssh.example.com', 'ssh2.example.com'] }));
    Object.assign(TestBed.inject(GitHostConnectionsApi), { patch });
    fixture.componentInstance.repositoryChanged('ssh://git@ssh.example.com:2222/acme/app.git');
    fixture.componentInstance.continueFromRepository();
    fixture.detectChanges();
    const el = fixture.nativeElement as HTMLElement;
    expect(el.querySelector('[data-testid="new-connection"]')).not.toBeNull();
    const add = el.querySelector<HTMLButtonElement>('[data-testid="add-repository-host"]');
    expect(add?.textContent).toContain('Allow ssh.example.com on Gitea');
    add!.click();
    expect(patch).toHaveBeenCalledWith(gitea.owner, 'c1', { allowed_repository_hosts: ['ssh2.example.com', 'ssh.example.com'] });
    expect(list).toHaveBeenCalledTimes(2);
    expect(fixture.componentInstance.selectedConnectionId()).toBe('c1');
  });

  describe('for a GitHub repository with no installation', () => {
    const installUrl = 'https://github.com/apps/gradient-ci/installations/new';

    function gitHostStep(config: object, superuser: boolean, list = vi.fn(() => of<GitHostConnectionSummary[]>([]))) {
      const fixture = render(WIZARD, {}, {}, ['createTask', 'manageIntegrations'], undefined, [], list, config, superuser);
      fixture.componentInstance.repositoryChanged('https://github.com/acme/app');
      fixture.componentInstance.continueFromRepository();
      fixture.detectChanges();
      const el = fixture.nativeElement as HTMLElement;
      return { el, list, step: fixture.componentInstance.step(), notice: el.querySelector('[data-testid="no-connection"]')?.textContent ?? '', link: el.querySelector<HTMLAnchorElement>('[data-testid="github-app-install"]') };
    }

    it('shows when the server has no GitHub App', () => {
      const { notice, link } = gitHostStep({ githubAppEnabled: false }, true);
      expect(notice).toContain('No GitHub App on this server');
      expect(link).toBeNull();
    });

    it('link the instance admin to the admin page for a server with no GitHub App', () => {
      const setupLink = (superuser: boolean) => gitHostStep({ githubAppEnabled: false }, superuser).el.querySelector('[data-testid="github-app-setup-link"]');
      expect(setupLink(true)?.getAttribute('href')).toBe('/admin/git-host-connections');
      TestBed.resetTestingModule();
      expect(setupLink(false)).toBeNull();
    });

    it('allow instance admins to install the app in the same tab', () => {
      const { link } = gitHostStep({ githubAppEnabled: true, githubAppInstallUrl: installUrl }, true);
      expect(link?.getAttribute('href')).toBe(installUrl);
      expect(link?.hasAttribute('target')).toBe(false);
    });

    it('lets every user who can create tasks install the GitHub App', () => {
      const { notice, link } = gitHostStep({ githubAppEnabled: true, githubAppInstallUrl: installUrl }, false);
      expect(notice).toContain('acme has no GitHub App installed');
      expect(link?.getAttribute('href')).toBe(installUrl);
    });

    it('skips the Git Host step when nobody in the wizard can install the GitHub App', () => {
      const { step, notice } = gitHostStep({ githubAppEnabled: true, githubAppInstallUrl: null }, false);
      expect(step).toBe('triggers');
      expect(notice).toBe('');
    });

    it('Save input only on exit through the link for the GitHub App', () => {
      const { el } = gitHostStep({ githubAppEnabled: true, githubAppInstallUrl: installUrl }, true);
      expect(readConnectRepositoryWizardInputFromSessionStorage()).toBeNull();
      el.querySelector('app-github-app-install-link')!.dispatchEvent(new MouseEvent('click', { bubbles: true }));
      expect(readConnectRepositoryWizardInputFromSessionStorage()).toEqual(expect.objectContaining({
        project: 'acme',
        step: 'git-host',
        form: expect.objectContaining({ repository: 'https://github.com/acme/app', name: 'app' }),
      }));
      sessionStorage.clear();
      TestBed.resetTestingModule();
      const setup = gitHostStep({ githubAppEnabled: false }, true).el;
      vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
      setup.querySelector<HTMLAnchorElement>('[data-testid="github-app-setup-link"]')!.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
      expect(readConnectRepositoryWizardInputFromSessionStorage()?.step).toBe('git-host');
    });
  });

  describe('saved wizard input', () => {
    const savedForm = { repository: 'https://github.com/acme/app', display_name: 'App', name: 'app', wildcard: 'checks.**', branch: 'main', polling: false, cron: '', exec_enabled: false };

    it('Restore saved input once at the step that the user left', () => {
      const list = vi.fn(() => of<GitHostConnectionSummary[]>([]));
      saveProjectWizardDraftToSessionStorage({ project: 'acme', step: 'git-host', form: savedForm, selectedConnectionId: null });
      const comp = render(WIZARD, {}, {}, ['createTask', 'manageIntegrations'], undefined, [], list).componentInstance;
      expect(comp.step()).toBe('git-host');
      expect(comp.form).toEqual(expect.objectContaining({ repository: 'https://github.com/acme/app', display_name: 'App', wildcard: 'checks.**', branch: 'main', polling: false }));
      expect(list).toHaveBeenCalled();
      expect(readConnectRepositoryWizardInputFromSessionStorage()).toBeNull();
    });

    it('Delete saved input from another project or a project without access', () => {
      saveProjectWizardDraftToSessionStorage({ project: 'other', step: 'git-host', form: savedForm, selectedConnectionId: null });
      expect(render(WIZARD, {}).componentInstance.step()).toBe('repository');
      expect(readConnectRepositoryWizardInputFromSessionStorage()).toBeNull();
      TestBed.resetTestingModule();
      saveProjectWizardDraftToSessionStorage({ project: 'acme', step: 'git-host', form: savedForm, selectedConnectionId: null });
      expect(render(WIZARD, {}, {}, []).componentInstance.step()).toBe('repository');
      expect(readConnectRepositoryWizardInputFromSessionStorage()).toBeNull();
    });

    it("Preselect as usual when the restored connection isn't in the list", () => {
      const fits = { id: 'c1', name: 'github', display_name: 'GitHub', owner: { type: 'instance' }, git_host_type: 'github',
        base_url: 'https://github.com', repository_fit: { fits: true, can_be_selected: true } } as GitHostConnectionSummary;
      saveProjectWizardDraftToSessionStorage({ project: 'acme', step: 'git-host', form: savedForm, selectedConnectionId: 'gone' });
      expect(render(WIZARD, {}, {}, undefined, undefined, [fits]).componentInstance.selectedConnectionId()).toBe('c1');
    });

    function saveGitHostStepInputAndRenderWizardWithOneGithubAppInstallation(
      superuser: boolean,
      owner: GitHostConnectionSummary['owner'] = { type: 'instance' },
      linkedAccountCanGrant = false,
    ): HTMLElement {
      const installation = { id: 'c1', name: 'github', display_name: 'GitHub', owner, git_host_type: 'github',
        account_login: 'acme', repository_fit: { fits: true, can_be_selected: true, linked_account_can_grant: linkedAccountCanGrant } } as GitHostConnectionSummary;
      saveProjectWizardDraftToSessionStorage({ project: 'acme', step: 'git-host', form: savedForm, selectedConnectionId: null });
      const fixture = render(WIZARD, {}, {}, undefined, undefined, [installation], undefined, {}, superuser);
      fixture.detectChanges();
      return fixture.nativeElement as HTMLElement;
    }

    it('after returning from the GitHub App page with saved wizard input, shows the repository grant sentence for the preselected instance connection and the superuser link to that connection on the admin page', () => {
      const el = saveGitHostStepInputAndRenderWizardWithOneGithubAppInstallation(true);
      expect(el.querySelector('[data-testid="connection-requires-repository-grant-text"]')?.textContent).toContain(
        'No task can use this connection without a repository grant for the project.',
      );
      expect(el.querySelector('[data-testid="manage-repository-grants-link"]')?.getAttribute('href')).toBe('/admin/git-host-connections?connection=c1');
    });

    it('non-superuser sees repository grant sentence for selected instance connection without admin page link', () => {
      const el = saveGitHostStepInputAndRenderWizardWithOneGithubAppInstallation(false);
      expect(el.querySelector('[data-testid="connection-requires-repository-grant-text"]')?.textContent).toContain(
        'No task can use this connection without a repository grant for the project.',
      );
      expect(el.querySelector('[data-testid="manage-repository-grants-link"]')).toBeNull();
    });

    it('tells a user with a GitHub login that creating the task grants the GitHub App when their account can push', () => {
      const el = saveGitHostStepInputAndRenderWizardWithOneGithubAppInstallation(false, { type: 'instance' }, true);
      const text = el.querySelector('[data-testid="connection-requires-repository-grant-text"]')?.textContent ?? '';
      expect(text).toContain('if your GitHub account can push to the repository');
      expect(text).not.toContain('No task can use this connection');
    });

    it('waits on return from GitHub until the connection of the new installation exists and selects it', () => {
      vi.useFakeTimers();
      const other = { id: 'c0', name: 'gitea', display_name: 'Gitea', owner: { type: 'project', name: 'acme' }, git_host_type: 'gitea',
        repository_fit: { fits: false, can_be_selected: false } } as GitHostConnectionSummary;
      const installation = { id: 'c1', name: 'github', display_name: 'GitHub', owner: { type: 'instance' }, git_host_type: 'github',
        account_login: 'acme', github_installation_id: 77, repository_fit: { fits: true, can_be_selected: true } } as GitHostConnectionSummary;
      let installed = false;
      const list = vi.fn(() => of(installed ? [other, installation] : [other]));
      saveProjectWizardDraftToSessionStorage({ project: 'acme', step: 'git-host', form: savedForm, selectedConnectionId: null });
      const fixture = render({ installation_id: '77' }, {}, {}, undefined, undefined, [], list);
      const el = fixture.nativeElement as HTMLElement;

      expect(el.textContent).toContain('Waiting for the GitHub App installation');
      installed = true;
      vi.advanceTimersByTime(2000);
      fixture.detectChanges();

      expect(fixture.componentInstance.selectedConnectionId()).toBe('c1');
      expect(el.textContent).not.toContain('Waiting for the GitHub App installation');
      expect(el.querySelector('[data-testid="installation-connection-failed"]')).toBeNull();
      vi.useRealTimers();
    });

    it('points to the approval in the project settings when no connection shows up after the return from GitHub', () => {
      vi.useFakeTimers();
      saveProjectWizardDraftToSessionStorage({ project: 'acme', step: 'git-host', form: savedForm, selectedConnectionId: null });
      const fixture = render({ installation_id: '77' }, {});
      vi.advanceTimersByTime(16000);
      fixture.detectChanges();

      const hint = (fixture.nativeElement as HTMLElement).querySelector('[data-testid="installation-connection-failed"]');
      expect(hint?.textContent).toContain('the approval is still pending');
      expect(hint?.querySelector('a')?.getAttribute('href')).toBe('/project/acme/git-host-connections');
      vi.useRealTimers();
    });

    it('selectedTeamConnectionShowsRepositoryGrantSentenceAndSuperuserGrantsLinkInWizard', () => {
      const el = saveGitHostStepInputAndRenderWizardWithOneGithubAppInstallation(true, { type: 'team', name: 'acme-team' });
      expect(el.querySelector('[data-testid="connection-requires-repository-grant-text"]')?.textContent).toContain(
        'No task can use this connection without a repository grant for the project.',
      );
      expect(el.querySelector('[data-testid="manage-repository-grants-link"]')?.getAttribute('href')).toBe('/team/acme-team/git-host-connections?connection=c1');
    });

    it('showsRepositoryGrantSentenceWithoutGrantsLinkForNonSuperuser', () => {
      const el = saveGitHostStepInputAndRenderWizardWithOneGithubAppInstallation(false, { type: 'team', name: 'acme-team' });
      expect(el.querySelector('[data-testid="connection-requires-repository-grant-text"]')?.textContent).toContain(
        'No task can use this connection without a repository grant for the project.',
      );
      expect(el.querySelector('[data-testid="manage-repository-grants-link"]')).toBeNull();
    });

    it('projectOwnedSelectedGitHostConnectionHasNoRepositoryGrantSentence', () => {
      const el = saveGitHostStepInputAndRenderWizardWithOneGithubAppInstallation(true, { type: 'project', name: 'acme' });
      expect(el.querySelector('[data-testid="connection-requires-repository-grant-text"]')).toBeNull();
    });

    it('Clear saved input on wizard cancel', () => {
      const fixture = render(WIZARD, {});
      fixture.componentInstance.saveWizardInputAndStepToSessionStorage();
      const cancel = Array.from((fixture.nativeElement as HTMLElement).querySelectorAll<HTMLAnchorElement>('a')).find((a) => a.textContent?.includes('Back'))!;
      vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
      cancel.click();
      expect(readConnectRepositoryWizardInputFromSessionStorage()).toBeNull();
    });
  });
});
