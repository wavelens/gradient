/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, computed, inject, signal } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { ActivatedRoute, Router, RouterLink } from '@angular/router';
import { Observable, Subject, catchError, finalize, forkJoin, map, of, switchMap, tap } from 'rxjs';
import { docsUrl } from '@core/docs';
import { ProjectTaskRepositorySummary, RepositoryTask, SyncOutcome, accessTo } from '@core/models';
import { injectProject } from '@core/resolvers/project-access.resolver';
import { ApiError } from '@core/services/api.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NotifyService } from '@core/services/notify.service';
import { ProjectGitRepositoryService } from '@core/services/project-git-repository.service';
import { TasksService } from '@core/services/tasks.service';
import {
  BadgeComponent,
  ButtonComponent,
  DividerComponent,
  LabelExplanationButtonComponent,
  LoadStateComponent,
  MessageBannerComponent,
  PageLayoutComponent,
  RowComponent,
  RowListComponent,
  SettingsSectionComponent,
} from '@gradient/ui/ui';
import { AccessService, SettingsAccessStateBadgeComponent, requestIfProjectMember } from '@shared/access';
import { ConfirmService } from '@shared/confirm';
import { commitLabel, commitWebUrl, repositoryPath, repositoryWebUrl } from '@shared/evaluation';
import { links } from '@shared/routing';
import { RelativeTimePipe, plural } from '@shared/text';
import { ProjectSettingsNavigationComponent } from '../project-settings-navigation/project-settings-navigation.component';
import { ChangeRepositoryGitHostDialogComponent } from './change-repository-git-host-dialog.component';
import { describePushSync, isOutsideStateFile } from './repository-sync-state';

const MAX_LISTED_TASK_NAMES = 5;

function taskNamesOrCount(names: string[]): string {
  return names.length > MAX_LISTED_TASK_NAMES ? plural(names.length, 'task') : names.join(', ');
}

export function splitAtBackticks(message: string): { text: string; code: boolean }[] {
  const parts = message.split('`');
  if (parts.length % 2 === 0) return [{ text: message, code: false }];
  return parts.map((text, index) => ({ text, code: index % 2 === 1 })).filter(({ text }) => text);
}

export function describeSyncOutcome(outcome: SyncOutcome): string {
  const changes = [
    { tasks: outcome.created_tasks, verb: 'created' },
    { tasks: outcome.updated_tasks, verb: 'updated' },
    { tasks: outcome.deactivated_tasks, verb: 'deactivated' },
  ]
    .filter(({ tasks }) => tasks.length > 0)
    .map(({ tasks, verb }) => `${verb} ${taskNamesOrCount(tasks)}`);
  return `Sync finished: ${changes.join('; ') || 'no changes'}`;
}

export function repositoryRemovalConsequence(tasks: RepositoryTask[], canDeleteTasks: boolean): string {
  if (!tasks.length) return 'This repository has no tasks in the project.';
  if (canDeleteTasks) return 'Select tasks to delete them with all their evaluations. All other tasks stay in the project as editable configurations.';
  return `These tasks stay in the project: ${tasks.map((task) => task.name).join(', ')}.`;
}

@Component({
  selector: 'app-project-repository',
  standalone: true,
  imports: [
    BadgeComponent,
    ButtonComponent,
    ChangeRepositoryGitHostDialogComponent,
    DividerComponent,
    LabelExplanationButtonComponent,
    LoadStateComponent,
    MessageBannerComponent,
    PageLayoutComponent,
    ProjectSettingsNavigationComponent,
    RelativeTimePipe,
    RouterLink,
    RowComponent,
    RowListComponent,
    SettingsAccessStateBadgeComponent,
    SettingsSectionComponent,
  ],
  templateUrl: './project-repository.component.html',
  styles: `
    .text-link { text-decoration: underline; }
    .repository-url { overflow-wrap: anywhere; }
    .sync-error-text { display: block; overflow-wrap: anywhere; }
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ProjectRepositoryComponent implements OnInit {
  private readonly repositoryService = inject(ProjectGitRepositoryService);
  private readonly tasksService = inject(TasksService);
  private readonly resolvedProject = injectProject();
  private readonly accessService = inject(AccessService);
  private readonly crumbs = inject(BreadcrumbsService);
  private readonly notify = inject(NotifyService);
  private readonly confirm = inject(ConfirmService);
  private readonly router = inject(Router);
  private readonly params = inject(ActivatedRoute).snapshot.paramMap;
  private readonly repositoryId = this.params.get('repositoryId') ?? '';

  protected readonly projectName = this.params.get('project') ?? '';
  protected readonly links = links;
  protected readonly commitLabel = commitLabel;
  protected readonly describePushSync = describePushSync;
  protected readonly fieldsUrl = docsUrl('guides/tasks-in-gradient-toml/#fields');
  protected readonly stateFileGuideUrl = docsUrl('guides/tasks-in-gradient-toml/#2-add-the-repository');
  protected readonly connectionsPageLink = links.projectPage(this.projectName, 'git-host-connections');
  protected readonly membersPageLink = links.projectPage(this.projectName, 'members');

  private readonly reloadRequests = new Subject<void>();
  protected readonly loading = signal(true);
  protected readonly loadError = signal<unknown>(null);
  protected readonly repository = signal<ProjectTaskRepositorySummary | null>(null);
  protected readonly syncing = signal(false);
  protected readonly repositoryToConnect = signal<ProjectTaskRepositorySummary | null>(null);

  protected readonly access = computed(() => accessTo(this.resolvedProject(), 'createTask', 'editTask', 'manageTriggers'));
  protected readonly breadcrumb = computed(() =>
    this.crumbs.projectSettings(this.projectName, { label: 'Repositories', link: links.projectPage(this.projectName, 'repositories') }),
  );
  protected readonly path = computed(() => repositoryPath(this.repository()?.repository ?? '') || 'Repository');
  protected readonly webUrl = computed(() => repositoryWebUrl(this.repository()?.repository ?? ''));
  protected readonly commitUrl = computed(() => commitWebUrl(this.repository()?.repository ?? '', this.repository()?.last_applied_commit_hash));
  protected readonly failedCommitUrl = computed(() => commitWebUrl(this.repository()?.repository ?? '', this.repository()?.last_failed_commit_hash));
  protected readonly outsideStateFile = computed(() => {
    const entry = this.repository();
    return !!entry && isOutsideStateFile(entry, this.access());
  });
  protected readonly syncErrorParts = computed(() => splitAtBackticks(this.repository()?.last_sync_error ?? ''));
  protected readonly canChangeRepository = computed(() => this.accessService.isWritable(this.access()) && !this.repository()?.managed);
  protected readonly canRemove = computed(() => this.canChangeRepository() || (this.access().canEdit && this.outsideStateFile()));

  constructor() {
    this.reloadRequests
      .pipe(
        tap(() => {
          this.loading.set(true);
          this.loadError.set(null);
        }),
        switchMap(() =>
          requestIfProjectMember(this.resolvedProject(), () => this.repositoryService.list(this.projectName)).pipe(
            map((entries) => () => this.repository.set(entries.find((entry) => entry.id === this.repositoryId) ?? null)),
            catchError((error: unknown) => of(() => this.showLoadFailure(error))),
          ),
        ),
        takeUntilDestroyed(),
      )
      .subscribe((showResult) => {
        showResult();
        this.loading.set(false);
      });
  }

  ngOnInit(): void {
    this.loadRepository();
  }

  protected loadRepository(): void {
    this.reloadRequests.next();
  }

  protected showSavedConnection(saved: ProjectTaskRepositorySummary): void {
    if (saved.last_sync_failed) this.notify.failure('Connection saved, but the sync failed.', null);
    else this.notify.success('Connection saved');
    this.repository.set(saved);
  }

  protected sync(): void {
    if (this.syncing()) return;
    this.syncing.set(true);
    this.repositoryService
      .syncTasks(this.projectName, this.repositoryId)
      .pipe(
        finalize(() => {
          this.syncing.set(false);
          this.loadRepository();
        }),
      )
      .subscribe({
        next: (outcome) => this.notify.success(describeSyncOutcome(outcome)),
        error: (error: unknown) => this.notify.failure(`Failed to sync ${this.path()}`, error),
      });
  }

  protected startRemove(repository: ProjectTaskRepositorySummary): void {
    const canDeleteTasks = this.canChangeRepository() && !this.outsideStateFile();
    this.confirm
      .confirm({
        title: 'Remove repository',
        target: repository.repository,
        consequence: repositoryRemovalConsequence(repository.tasks, canDeleteTasks),
        checkGroups:
          canDeleteTasks && repository.tasks.length
            ? [{ label: 'Tasks to delete', items: repository.tasks.map((task) => ({ value: task.name, label: task.name, description: task.display_name })) }]
            : [],
        confirmLabel: 'Remove repository',
        failure: 'Failed to remove the repository.',
        action: (taskNames = []) =>
          this.repositoryService
            .remove(this.projectName, repository.id)
            .pipe(switchMap(() => this.deleteTasks(repository.tasks.filter((task) => taskNames.includes(task.name))))),
      })
      .subscribe((failures) => {
        if (failures.length) {
          const summary = `Repository removed, but the deletion failed for ${failures.map(({ task }) => task.name).join(', ')}`;
          const published = failures.find(({ error }) => error instanceof ApiError && error.publishedSbomCount !== undefined)?.task.name;
          if (published === undefined) this.notify.failure(summary, failures[0].error);
          else {
            const command = () => void this.router.navigateByUrl(links.taskPage(this.projectName, published, 'settings'));
            const explanation = new ApiError(`Task ${published} has published SBOMs. Delete the task in its settings.`, 409);
            this.notify.failure(summary, explanation, { label: 'Task settings', command });
          }
        } else {
          this.notify.success('Repository removed');
        }
        void this.router.navigateByUrl(links.projectPage(this.projectName, 'repositories'));
      });
  }

  private deleteTasks(tasks: RepositoryTask[]): Observable<{ task: RepositoryTask; error: unknown }[]> {
    if (!tasks.length) return of([]);
    return forkJoin(
      tasks.map((task) =>
        this.tasksService.deleteTask(this.projectName, task.name, 0).pipe(
          map(() => null),
          catchError((error: unknown) => of({ task, error })),
        ),
      ),
    ).pipe(map((results) => results.filter((result) => result !== null)));
  }

  private showLoadFailure(error: unknown): void {
    if (this.repository()) this.notify.failure('Failed to reload the repository', error);
    else this.loadError.set(error);
  }
}
