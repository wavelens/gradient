/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, inject, input } from '@angular/core';
import { Router } from '@angular/router';
import { ButtonComponent } from '@gradient/ui/ui';
import { ConfigService } from '@core/services/config.service';
import { saveGitHubAppInstallReturnUrlToSessionStorage } from './github-app-return-url-storage';

@Component({
  selector: 'app-github-app-install-link',
  standalone: true,
  imports: [ButtonComponent],
  template: `
    @if (installUrl) {
      <a grButton label="Install on GitHub" icon="add" [size]="size()" [severity]="primary() ? 'primary' : 'secondary'"
        [href]="installUrl" data-testid="github-app-install" (click)="rememberReturnUrl()"></a>
    }
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class GithubAppInstallLinkComponent {
  protected readonly installUrl = inject(ConfigService).githubAppInstallUrl;
  private readonly router = inject(Router);
  primary = input(false);
  size = input<'small' | 'normal'>('normal');

  protected rememberReturnUrl(): void {
    saveGitHubAppInstallReturnUrlToSessionStorage(this.router.url);
  }
}
