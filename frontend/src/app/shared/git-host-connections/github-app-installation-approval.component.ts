/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, OnInit, inject, input, output, signal } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { finalize } from 'rxjs';
import { ButtonComponent, MessageBannerComponent, RowComponent, RowListComponent, SettingsSectionComponent } from '@gradient/ui/ui';
import { PendingInstallation } from '@core/models';
import { apiErrorMessage } from '@core/services/api.service';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { NotifyService } from '@core/services/notify.service';
import { RelativeTimePipe } from '@shared/text';

@Component({
  selector: 'app-github-app-installation-approval',
  standalone: true,
  imports: [ButtonComponent, MessageBannerComponent, RelativeTimePipe, RowComponent, RowListComponent, SettingsSectionComponent],
  template: `
    @if (loadError(); as error) {
      <gr-message-banner type="error" data-testid="pending-installations-error">{{ error }}</gr-message-banner>
    } @else if (pendingInstallations().length > 0) {
      <gr-settings-section title="GitHub App installations waiting for approval" [card]="false" data-testid="pending-installations"
        description="A user with no linked Gradient account installed the GitHub App. Before approval, tasks can't use these installations. Approval doesn't grant access to repositories.">
        <gr-row-list>
          @for (installation of pendingInstallations(); track installation.github_installation_id) {
            <gr-row icon="hub">
              {{ installation.account_login ?? 'Installation ' + installation.github_installation_id }}
              <span slot="meta">
                @if (installation.account_login) { Installation {{ installation.github_installation_id }}, }
                installed {{ installation.created_at | relativeTime }}
              </span>
              <button slot="actions" grButton label="Approve" icon="check" size="small"
                [attr.aria-label]="'Approve installation ' + installation.github_installation_id"
                [loading]="approvingInstallationId() === installation.github_installation_id" [disabled]="approvingInstallationId() !== null"
                (click)="approve(installation)" data-testid="approve-installation"></button>
            </gr-row>
          }
        </gr-row-list>
      </gr-settings-section>
    }
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class GitHubAppInstallationApprovalComponent implements OnInit {
  private readonly api = inject(GitHostConnectionsApi);
  private readonly notify = inject(NotifyService);
  private readonly destroyRef = inject(DestroyRef);

  readonly project = input.required<string>();
  readonly approved = output<void>();

  protected readonly pendingInstallations = signal<PendingInstallation[]>([]);
  protected readonly approvingInstallationId = signal<number | null>(null);
  protected readonly loadError = signal<string | null>(null);

  ngOnInit(): void {
    this.api
      .listPendingGithubAppInstallations(this.project())
      .pipe(takeUntilDestroyed(this.destroyRef))
      .subscribe({
        next: (installations) => this.pendingInstallations.set(installations),
        error: (error: unknown) => this.loadError.set(apiErrorMessage(error, 'Failed to load GitHub App installations')),
      });
  }

  approve(installation: PendingInstallation): void {
    const installationId = installation.github_installation_id;
    if (this.approvingInstallationId() !== null) return;
    this.approvingInstallationId.set(installationId);
    this.api
      .approveGitHubAppInstallation(this.project(), installationId, false)
      .pipe(finalize(() => this.approvingInstallationId.set(null)))
      .subscribe({
        next: () => {
          this.pendingInstallations.update((list) => list.filter((pending) => pending.github_installation_id !== installationId));
          this.notify.success('Approved the GitHub App installation');
          this.approved.emit();
        },
        error: (error: unknown) => this.notify.failure("Couldn't approve the GitHub App installation", error),
      });
  }
}
