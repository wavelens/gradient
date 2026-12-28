/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, inject, input, signal } from '@angular/core';
import { takeUntilDestroyed, toObservable } from '@angular/core/rxjs-interop';
import { RouterLink } from '@angular/router';
import { catchError, EMPTY, filter, map, switchMap, tap } from 'rxjs';
import { MessageBannerComponent } from '@gradient/ui/ui';
import { ProjectGitRepositoryService } from '@core/services/project-git-repository.service';
import { repositoryPath } from '@shared/evaluation';
import { runReloadIntervalWhileTabVisible } from '@shared/paging';
import { links } from '@shared/routing';

@Component({
  selector: 'app-sync-failed-banner',
  standalone: true,
  imports: [MessageBannerComponent, RouterLink],
  template: `
    @if (failedRepositories().length) {
      <gr-message-banner type="error" data-testid="sync-failed-banner">
        The last sync of gradient.toml failed for {{ failedNames() }}.
        <a [routerLink]="failureLink()">{{ failedRepositories().length === 1 ? 'Open repository' : 'Open Self-Managed Repositories' }}</a>
      </gr-message-banner>
    }
  `,
  styles: ':host { display: contents; }',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class SyncFailedBannerComponent {
  private readonly repositories = inject(ProjectGitRepositoryService);
  readonly projectUrlName = input.required<string>();
  protected readonly failedRepositories = signal<{ id: string; repository: string }[]>([]);
  protected readonly failedNames = computed(() => this.failedRepositories().map(({ repository }) => repositoryPath(repository)).join(', '));
  protected readonly failureLink = computed(() => {
    const [first, ...others] = this.failedRepositories();
    return first && !others.length
      ? links.projectRepository(this.projectUrlName(), first.id)
      : links.projectPage(this.projectUrlName(), 'repositories');
  });

  constructor() {
    toObservable(this.projectUrlName)
      .pipe(
        tap(() => this.failedRepositories.set([])),
        switchMap(() => this.loadFailedRepositories()),
        takeUntilDestroyed(),
      )
      .subscribe();
    runReloadIntervalWhileTabVisible(() => this.loadFailedRepositories(), 60_000);
  }

  private loadFailedRepositories() {
    const project = this.projectUrlName();
    return this.repositories.list(project).pipe(
      filter(() => project === this.projectUrlName()),
      map((repositories) => repositories.filter((entry) => entry.last_sync_failed)),
      tap((repositories) => this.failedRepositories.set(repositories)),
      catchError(() => EMPTY),
    );
  }
}
