/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, Router, convertToParamMap, provideRouter } from '@angular/router';
import { of } from 'rxjs';
import type { GitHostConnectionSummary, TaskRepositoryResponse } from '@core/models';
import { ConfigService } from '@core/services/config.service';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { TasksService } from '@core/services/tasks.service';
import { TaskSetupStepsComponent } from './task-setup-steps.component';

const INSTALL_URL = 'https://github.com/apps/gradient-ci/installations/new';

const githubApp = {
  id: 'c1',
  owner: { type: 'instance' },
  name: 'github-acme',
  display_name: 'GitHub',
  git_host_type: 'github',
  account_login: 'acme',
  github_installation_id: 77,
} as GitHostConnectionSummary;

const repositoryUsing = (connection: GitHostConnectionSummary | null) => ({ git_host_connection: connection }) as TaskRepositoryResponse;

interface Setup {
  repository?: string;
  canEdit?: boolean;
  installUrl?: string | null;
  installationId?: string | null;
  responses?: (GitHostConnectionSummary | null)[];
}

function render({ repository = 'https://github.com/acme/infra', canEdit = true, installUrl = INSTALL_URL, installationId = null, responses = [null] }: Setup = {}) {
  let call = 0;
  const getRepository = vi.fn(() => of(repositoryUsing(responses[Math.min(call++, responses.length - 1)])));
  const approveGitHubAppInstallation = vi.fn(() => of(true));
  TestBed.configureTestingModule({
    imports: [TaskSetupStepsComponent],
    providers: [
      { provide: ConfigService, useValue: { githubAppInstallUrl: installUrl } },
      { provide: TasksService, useValue: { getRepository } },
      { provide: GitHostConnectionsApi, useValue: { approveGitHubAppInstallation } },
      provideRouter([]),
      { provide: ActivatedRoute, useValue: { snapshot: { queryParamMap: convertToParamMap(installationId ? { installation_id: installationId } : {}) } } },
    ],
  });
  const navigate = vi.spyOn(TestBed.inject(Router), 'navigate').mockResolvedValue(true);
  const fixture = TestBed.createComponent(TaskSetupStepsComponent);
  fixture.componentRef.setInput('project', 'acme');
  fixture.componentRef.setInput('task', 'infra');
  fixture.componentRef.setInput('repository', repository);
  fixture.componentRef.setInput('canEdit', canEdit);
  const linked = vi.fn();
  fixture.componentInstance.taskLinked.subscribe(linked);
  fixture.detectChanges();
  const step = () => {
    fixture.detectChanges();
    return (fixture.nativeElement as HTMLElement).querySelector('[data-testid="setup-step-install-github-app"]');
  };
  const warning = () => (fixture.nativeElement as HTMLElement).querySelector('[data-testid="setup-step-install-not-linked"]');
  return { step, warning, getRepository, navigate, linked, approveGitHubAppInstallation };
}

describe('TaskSetupStepsComponent', () => {
  afterEach(() => vi.useRealTimers());

  it('recommends installing the GitHub App to an editor of a github.com task without it', () => {
    const { step } = render();
    expect(step()?.textContent).toContain('Build every push and pull request');
    expect(step()?.querySelector('[data-testid="github-app-install"]')?.getAttribute('href')).toBe(INSTALL_URL);
  });

  it.each<[string, Setup]>([
    ['the task already uses the GitHub App', { responses: [githubApp] }],
    ['the viewer cannot edit the task', { canEdit: false }],
    ['the repository is not on github.com', { repository: 'https://codeberg.org/acme/infra' }],
    ['the instance has no GitHub App', { installUrl: null }],
  ])('shows no step when %s', (_, setup) => {
    expect(render(setup).step()).toBeNull();
  });

  it('asks the server nothing for viewers who cannot install the GitHub App', () => {
    expect(render({ canEdit: false }).getRepository).not.toHaveBeenCalled();
  });

  it('waits after the return from GitHub until the task uses the installation, then hides the step', () => {
    vi.useFakeTimers();
    const { step, linked, navigate, approveGitHubAppInstallation } = render({ installationId: '77', responses: [null, null, githubApp] });
    expect(approveGitHubAppInstallation).toHaveBeenCalledWith('acme', 77, true);

    expect(step()?.textContent).toContain('Linking the GitHub App');
    expect(navigate).toHaveBeenCalledWith([], expect.objectContaining({ queryParams: { installation_id: null, setup_action: null } }));

    vi.advanceTimersByTime(2000);

    expect(step()).toBeNull();
    expect(linked).toHaveBeenCalledTimes(1);
  });

  it('points to the repository page when the task stays unlinked after the return from GitHub', () => {
    vi.useFakeTimers();
    const { step, linked, warning } = render({ installationId: '77' });

    vi.advanceTimersByTime(16000);

    expect(step()?.querySelector('[data-testid="github-app-install"]')).not.toBeNull();
    expect(warning()?.querySelector('a')?.getAttribute('href')).toBe('/project/acme/task/infra/repository');
    expect(linked).not.toHaveBeenCalled();
  });
});
