/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, OnInit, computed, effect, inject, input, output, signal, untracked } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { ActivatedRoute, Router, RouterLink } from '@angular/router';
import { defaultIfEmpty, finalize, map } from 'rxjs';
import { MessageBannerComponent } from '@gradient/ui/ui';
import { ConfigService } from '@core/services/config.service';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { TasksService } from '@core/services/tasks.service';
import { repositoryHost } from '@shared/git';
import { links } from '@shared/routing/links';
import { GithubAppInstallLinkComponent } from '@shared/git-host-connections/github-app-install-link.component';
import { parseInstallationId, waitForConnectionByInstallation } from '@shared/git-host-connections/github-app-installation-connection';

export type RecommendedSetupStepKind = 'install_github_app';

@Component({
  selector: 'app-task-setup-steps',
  standalone: true,
  imports: [MessageBannerComponent, GithubAppInstallLinkComponent, RouterLink],
  template: `
    @for (step of steps(); track step) {
      @switch (step) {
        @case ('install_github_app') {
          <gr-message-banner type="info" icon="bolt" data-testid="setup-step-install-github-app">
            <span class="setup-step">
              <span>Build every push and pull request, with checks on GitHub</span>
              @if (isPollingForInstallLink()) {
                <span class="text-secondary" role="status">Linking the GitHub App...</span>
              } @else {
                <app-github-app-install-link size="small" [primary]="true" />
              }
            </span>
          </gr-message-banner>
          @if (installLinkTimedOut()) {
            <gr-message-banner type="warning" data-testid="setup-step-install-not-linked">
              Gradient can't link this task to the GitHub App yet. Sign in to Gradient with GitHub, select this repository during install, or choose the connection on the
              <a [routerLink]="links.taskPage(project(), task(), 'repository')">Repository page</a>.
            </gr-message-banner>
          }
        }
      }
    }
  `,
  styles: `
    @use '@gradient/ui/styles/variables' as *;
    :host { display: block; }
    .setup-step { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: $spacing-sm; }
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class TaskSetupStepsComponent implements OnInit {
  private readonly tasks = inject(TasksService);
  private readonly route = inject(ActivatedRoute);
  private readonly router = inject(Router);
  private readonly destroyRef = inject(DestroyRef);
  private readonly gitHostConnections = inject(GitHostConnectionsApi);
  private readonly installUrl = inject(ConfigService).githubAppInstallUrl;

  readonly project = input.required<string>();
  readonly task = input.required<string>();
  readonly repository = input.required<string>();
  readonly canEdit = input(false);
  readonly taskLinked = output<void>();

  protected readonly isGitHubAppInstallation = signal<boolean | null>(null);
  protected readonly isPollingForInstallLink = signal(false);
  protected readonly installLinkTimedOut = signal(false);
  protected readonly links = links;

  private readonly mayInstallGitHubApp = computed(() => !!this.installUrl && this.canEdit() && repositoryHost(this.repository()) === 'github.com');

  protected readonly steps = computed<RecommendedSetupStepKind[]>(() =>
    this.mayInstallGitHubApp() && this.isGitHubAppInstallation() === false ? ['install_github_app'] : [],
  );

  constructor() {
    effect(() => {
      if (!this.mayInstallGitHubApp()) return;
      const project = this.project();
      const task = this.task();
      untracked(() => this.loadConnection(project, task));
    });
  }

  ngOnInit(): void {
    if (!this.mayInstallGitHubApp()) return;
    const installationId = parseInstallationId(this.route.snapshot.queryParamMap.get('installation_id'));
    if (installationId) this.pollUntilLinkedTo(installationId);
  }

  private loadConnection(project: string, task: string): void {
    this.tasks
      .getRepository(project, task)
      .pipe(takeUntilDestroyed(this.destroyRef))
      .subscribe({
        next: (repository) => this.isGitHubAppInstallation.set(repository.git_host_connection?.github_installation_id != null),
        error: () => this.isGitHubAppInstallation.set(null),
      });
  }

  private pollUntilLinkedTo(installationId: number): void {
    this.isPollingForInstallLink.set(true);
    this.installLinkTimedOut.set(false);
    void this.router.navigate([], {
      relativeTo: this.route,
      queryParams: { installation_id: null, setup_action: null },
      queryParamsHandling: 'merge',
      replaceUrl: true,
    });
    waitForConnectionByInstallation(
      (id) => this.gitHostConnections.approveGitHubAppInstallation(this.project(), id, true),
      () => this.tasks.getRepository(this.project(), this.task()).pipe(map((repository) => (repository.git_host_connection ? [repository.git_host_connection] : []))),
      installationId,
    )
      .pipe(
        defaultIfEmpty(null),
        finalize(() => this.isPollingForInstallLink.set(false)),
        takeUntilDestroyed(this.destroyRef),
      )
      .subscribe((connection) => {
        if (!connection) {
          this.installLinkTimedOut.set(true);
          return;
        }
        this.isGitHubAppInstallation.set(true);
        this.taskLinked.emit();
      });
  }
}
