/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, OnInit, computed, inject, signal } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { ActivatedRoute, Router } from '@angular/router';
import { finalize } from 'rxjs';
import { docsUrl } from '@core/docs';
import { ProjectTaskRepositorySummary, accessTo } from '@core/models';
import { injectProject } from '@core/resolvers/project-access.resolver';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NotifyService } from '@core/services/notify.service';
import { ProjectGitRepositoryService } from '@core/services/project-git-repository.service';
import { BadgeComponent, ButtonComponent, LabelExplanationButtonComponent, LoadStateComponent, PageLayoutComponent, RowComponent, RowListComponent } from '@gradient/ui/ui';
import { AccessService, SettingsAccessStateBadgeComponent, requestIfProjectMember } from '@shared/access';
import { repositoryPath } from '@shared/evaluation';
import { links } from '@shared/routing';
import { RelativeTimePipe, plural } from '@shared/text';
import { ProjectSettingsNavigationComponent } from '../project-settings-navigation/project-settings-navigation.component';
import { AddProjectRepositoryDialogComponent } from './add-project-repository-dialog.component';
import { repositorySyncBadge } from './repository-sync-state';

@Component({
  selector: 'app-project-repositories',
  standalone: true,
  imports: [
    AddProjectRepositoryDialogComponent,
    BadgeComponent,
    ButtonComponent,
    LabelExplanationButtonComponent,
    LoadStateComponent,
    PageLayoutComponent,
    ProjectSettingsNavigationComponent,
    RelativeTimePipe,
    RowComponent,
    RowListComponent,
    SettingsAccessStateBadgeComponent,
  ],
  templateUrl: './project-repositories.component.html',
  styles: '.repository-path { overflow-wrap: anywhere; }',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ProjectRepositoriesComponent implements OnInit {
  private readonly repositoryService = inject(ProjectGitRepositoryService);
  private readonly resolvedProject = injectProject();
  private readonly accessService = inject(AccessService);
  private readonly crumbs = inject(BreadcrumbsService);
  private readonly notify = inject(NotifyService);
  private readonly router = inject(Router);
  private readonly destroyRef = inject(DestroyRef);

  protected readonly projectName = inject(ActivatedRoute).snapshot.paramMap.get('project') ?? '';
  protected readonly links = links;
  protected readonly guideUrl = docsUrl('guides/tasks-in-gradient-toml/');
  protected readonly loading = signal(true);
  protected readonly loadError = signal<unknown>(null);
  protected readonly repositories = signal<ProjectTaskRepositorySummary[]>([]);
  protected readonly addDialogOpen = signal(false);

  protected readonly breadcrumb = computed(() => this.crumbs.projectSettings(this.projectName));
  protected readonly access = computed(() => accessTo(this.resolvedProject(), 'createTask', 'editTask', 'manageTriggers'));
  protected readonly canChangeList = computed(() => this.accessService.isWritable(this.access()));
  protected readonly emptyMessage = computed(() => {
    if (this.access().managed) return "The server's state file has no repositories for this project.";
    return this.canChangeList()
      ? 'Add a repository with a gradient.toml file on its default branch.'
      : 'Members with the role Write or Admin can add one.';
  });
  protected readonly rows = computed(() =>
    this.repositories().map((repository) => ({
      id: repository.id,
      path: repositoryPath(repository.repository),
      badge: repositorySyncBadge(repository, this.access()),
      taskCount: plural(repository.tasks.length, 'task'),
      lastSync: repository.gradient_sync_finished_at,
      lastSyncFailed: repository.last_sync_failed,
    })),
  );

  ngOnInit(): void {
    this.loadRepositories();
  }

  protected loadRepositories(): void {
    this.loading.set(true);
    this.loadError.set(null);
    requestIfProjectMember(this.resolvedProject(), () => this.repositoryService.list(this.projectName))
      .pipe(
        finalize(() => this.loading.set(false)),
        takeUntilDestroyed(this.destroyRef),
      )
      .subscribe({
        next: (repositories) => this.repositories.set(repositories),
        error: (error: unknown) => this.loadError.set(error),
      });
  }

  protected openAddedRepository(added: ProjectTaskRepositorySummary): void {
    if (added.last_sync_failed) this.notify.failure('Repository added, but the first sync failed.', null);
    else this.notify.success(`Repository added with ${plural(added.tasks.length, 'task')}`);
    void this.router.navigateByUrl(links.projectRepository(this.projectName, added.id));
  }
}
