/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, Router, UrlTree, convertToParamMap, provideRouter } from '@angular/router';
import { AuthService } from '@core/services/auth.service';
import { NotifyService } from '@core/services/notify.service';
import { saveProjectWizardDraftToSessionStorage } from '@shared/git-host-connections/connect-repository-wizard-unfinished-input-session-storage';
import { saveGitHubAppInstallReturnUrlToSessionStorage } from '@shared/git-host-connections/github-app-return-url-storage';
import { GitHubAppSetupRedirectComponent } from './github-app-setup-redirect.component';

const savedForm = { repository: 'https://github.com/acme/app', display_name: 'App', name: 'app', wildcard: 'checks.**', branch: 'main', polling: false, cron: '', exec_enabled: false };

function returnFromGitHub(query: Record<string, string>, superuser = false) {
  const notify = { notice: vi.fn() };
  TestBed.configureTestingModule({
    imports: [GitHubAppSetupRedirectComponent],
    providers: [
      provideRouter([]),
      { provide: ActivatedRoute, useValue: { snapshot: { queryParamMap: convertToParamMap(query), queryParams: query } } },
      { provide: AuthService, useValue: { user: () => ({ superuser }) } },
      { provide: NotifyService, useValue: notify },
    ],
  });
  const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
  TestBed.createComponent(GitHubAppSetupRedirectComponent).detectChanges();
  const target = navigate.mock.calls[0][0] as UrlTree;
  return { url: TestBed.inject(Router).serializeUrl(target), notify };
}

describe('GitHubAppSetupRedirectComponent', () => {
  afterEach(() => sessionStorage.clear());

  it('returns to the unfinished task wizard of the project with the new installation', () => {
    saveProjectWizardDraftToSessionStorage({ project: 'web', step: 'git-host', form: savedForm, selectedConnectionId: null });
    const { url, notify } = returnFromGitHub({ installation_id: '77', setup_action: 'install' }, true);
    expect(url).toBe('/project/web/connect?installation_id=77');
    expect(notify.notice).not.toHaveBeenCalled();
  });

  it('sends an instance admin without a wizard to the installations with the query from GitHub', () => {
    const { url } = returnFromGitHub({ installation_id: '77', setup_action: 'install' }, true);
    expect(url).toBe('/admin/git-host-connections?installation_id=77&setup_action=install');
  });

  it('sends a user without a wizard to the dashboard with a hint', () => {
    const { url, notify } = returnFromGitHub({ installation_id: '77', setup_action: 'install' });
    expect(url).toBe('/');
    expect(notify.notice).toHaveBeenCalledWith(expect.stringContaining('GitHub App installed'));
  });

  it('returns to the page where the user started the installation, with the query from GitHub', () => {
    saveGitHubAppInstallReturnUrlToSessionStorage('/project/web/task/app/repository');
    const { url, notify } = returnFromGitHub({ installation_id: '77', setup_action: 'install' }, true);
    expect(url).toBe('/project/web/task/app/repository?installation_id=77&setup_action=install');
    expect(notify.notice).not.toHaveBeenCalled();
  });

  it('prefers the page where the installation started over an unfinished wizard of another page', () => {
    saveProjectWizardDraftToSessionStorage({ project: 'web', step: 'git-host', form: savedForm, selectedConnectionId: null });
    saveGitHubAppInstallReturnUrlToSessionStorage('/project/web/task/app/repository');
    const { url } = returnFromGitHub({ installation_id: '77', setup_action: 'install' });
    expect(url).toBe('/project/web/task/app/repository?installation_id=77&setup_action=install');
  });

  it('resumes the wizard when the installation started there', () => {
    saveProjectWizardDraftToSessionStorage({ project: 'web', step: 'git-host', form: savedForm, selectedConnectionId: null });
    saveGitHubAppInstallReturnUrlToSessionStorage('/project/web/connect');
    const { url } = returnFromGitHub({ installation_id: '77', setup_action: 'install' });
    expect(url).toBe('/project/web/connect?installation_id=77');
  });

  it('ignores a stored return address that leaves the app', () => {
    saveGitHubAppInstallReturnUrlToSessionStorage('//evil.example/path');
    const { url } = returnFromGitHub({ installation_id: '77', setup_action: 'install' });
    expect(url).toBe('/');
  });

  it('explains a pending approval by an organization owner and returns to the wizard without waiting', () => {
    saveProjectWizardDraftToSessionStorage({ project: 'web', step: 'git-host', form: savedForm, selectedConnectionId: null });
    const { url, notify } = returnFromGitHub({ setup_action: 'request' });
    expect(url).toBe('/project/web/connect');
    expect(notify.notice).toHaveBeenCalledWith(expect.stringContaining('approval from an owner of the GitHub organization'));
  });
});
