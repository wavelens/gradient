/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, inject } from '@angular/core';
import { ActivatedRoute, Router, UrlTree } from '@angular/router';
import { LoadStateComponent } from '@gradient/ui/ui';
import { AuthService } from '@core/services/auth.service';
import { NotifyService } from '@core/services/notify.service';
import { links } from '@shared/routing';
import { readConnectRepositoryWizardInputFromSessionStorage } from '@shared/git-host-connections/connect-repository-wizard-unfinished-input-session-storage';
import { takeStoredReturnUrl } from '@shared/git-host-connections/github-app-return-url-storage';
import { parseInstallationId } from '@shared/git-host-connections/github-app-installation-connection';

const OWNER_APPROVAL_REQUIRED_MESSAGE =
  'The installation of the GitHub App needs approval from an owner of the GitHub organization. Connect the repository after that approval.';
const GITHUB_APP_INSTALLED_MESSAGE = 'GitHub App installed. Connect a repository in a project to use it.';

@Component({
  selector: 'app-github-app-setup-redirect',
  standalone: true,
  imports: [LoadStateComponent],
  template: `<gr-load-state [loading]="true" empty loadingMessage="Returning from GitHub..." />`,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class GitHubAppSetupRedirectComponent implements OnInit {
  private route = inject(ActivatedRoute);
  private router = inject(Router);
  private auth = inject(AuthService);
  private notify = inject(NotifyService);

  ngOnInit(): void {
    void this.router.navigateByUrl(this.getRedirectUrl(), { replaceUrl: true });
  }

  private getRedirectUrl(): UrlTree {
    const query = this.route.snapshot.queryParamMap;
    const installationId = parseInstallationId(query.get('installation_id'));
    const requested = query.get('setup_action') === 'request';
    const returnUrl = takeStoredReturnUrl();
    const saved = readConnectRepositoryWizardInputFromSessionStorage();
    if (saved && (!returnUrl || returnUrl.startsWith(this.router.serializeUrl(links.projectPage(saved.project, 'connect'))))) {
      if (requested) this.notify.notice(OWNER_APPROVAL_REQUIRED_MESSAGE);
      return !requested && installationId
        ? links.connectRepositoryPath(saved.project, installationId)
        : links.projectPage(saved.project, 'connect');
    }
    if (returnUrl) {
      if (requested) this.notify.notice(OWNER_APPROVAL_REQUIRED_MESSAGE);
      const previousPage = this.router.parseUrl(returnUrl);
      previousPage.queryParams = { ...previousPage.queryParams, ...this.route.snapshot.queryParams };
      return previousPage;
    }
    if (this.auth.user()?.superuser) {
      const installations = links.admin('git-host-connections');
      installations.queryParams = { ...this.route.snapshot.queryParams };
      return installations;
    }
    this.notify.notice(requested ? OWNER_APPROVAL_REQUIRED_MESSAGE : GITHUB_APP_INSTALLED_MESSAGE);
    return links.dashboard();
  }
}
