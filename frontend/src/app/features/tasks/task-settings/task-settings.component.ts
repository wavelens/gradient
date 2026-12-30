/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, ElementRef, Injector, OnInit, afterNextRender, computed, inject, signal, viewChild, ChangeDetectionStrategy } from '@angular/core';
import { CommonModule } from '@angular/common';
import { ActivatedRoute, Router } from '@angular/router';
import { FormsModule } from '@angular/forms';
import { Observable } from 'rxjs';
import { TasksService } from '@core/services/tasks.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { ProjectsService } from '@core/services/projects.service';
import { ConfigService } from '@core/services/config.service';
import { NotifyService } from '@core/services/notify.service';
import { apiErrorMessage } from '@core/services/api.service';
import { ConfirmService, confirmDeleteWithPublishedSboms } from '@shared/confirm';
import {
  ButtonComponent,
  CheckboxComponent,
  DialogComponent,
  FormFieldComponent,
  IconComponent,
  InputDirective,
  LoadStateComponent,
  MessageBannerComponent,
  PageLayoutComponent,
  RowComponent,
  SelectButtonComponent,
  SelectComponent,
  SettingsSectionComponent,
  SubmitDirective,
} from '@gradient/ui/ui';
import { EntityNameComponent, LabelHelpComponent, entityToPickerOption, formatEntityLabel } from '@shared/ui';
import { AccessService, WritableDirective, ManagedDisableDirective, SettingsAccessStateBadgeComponent, TaskRepositoryBannerComponent, disableFileTaskEditing } from '@shared/access';
import { NameFieldsComponent, RenameUrlNameComponent, fieldChecks, injectRevealFirstInvalid, maxDisplayNameCharacterCount, nameAvailability, splitLines, unsavedChanges } from '@shared/forms';
import { WildcardPatternEditorComponent, wildcardError } from '@shared/wildcard';
import { RESERVED_TASK_NAMES } from '../connect-repository/connect-repository.component';
import { CanComponentDeactivate } from '@core/guards/unsaved-changes.guard';
import { TaskResponse, ConcurrencyPolicy, PatchTaskRequest, TaskKind } from '@core/models';
import { injectTaskAccess } from '@core/resolvers/inject-access';
import { injectProject } from '@core/resolvers/project-access.resolver';
import { taskKindOptions } from '../task-kind-options';
import { links } from '@shared/routing';
import { TaskSettingsNavigationComponent } from '../task-settings-navigation/task-settings-navigation.component';
import { type TransferSkippedRow, buildTransferSkippedRows } from './transfer-skipped-rows';

interface TaskForm {
  display_name: string;
  description: string;
  wildcard: string;
  keep_evaluations: number | null;
  concurrency: ConcurrencyPolicy;
  wait_for_workers: boolean;
  retry_failed_builds: boolean;
  sign_outputs: boolean;
  enable_compile_cache: boolean;
  multi_node_evaluation: boolean;
  exec_enabled: boolean;
  only_evaluate: boolean;
  restrict_evaluation_fetches: boolean;
  extra_allowed_uri_prefixes: string;
  kind: TaskKind;
  channel_branch: string;
}

@Component({
  selector: 'app-task-settings',
  standalone: true,
  imports: [
    WildcardPatternEditorComponent,
    TaskSettingsNavigationComponent,
    CommonModule,
    FormsModule,
    DialogComponent,
    EntityNameComponent,
    ButtonComponent,
    InputDirective,
    SelectComponent,
    SelectButtonComponent,
    CheckboxComponent,
    LoadStateComponent,
    WritableDirective,
    ManagedDisableDirective,
    PageLayoutComponent,
    FormFieldComponent,
    IconComponent,
    LabelHelpComponent,
    SettingsSectionComponent,
    MessageBannerComponent,
    SettingsAccessStateBadgeComponent,
    RowComponent,
    SubmitDirective,
    NameFieldsComponent,
    RenameUrlNameComponent,
    TaskRepositoryBannerComponent,
  ],
  templateUrl: './task-settings.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './task-settings.component.scss',
})
export class TaskSettingsComponent implements OnInit, CanComponentDeactivate {
  protected readonly maxDisplayNameCharacterCount = maxDisplayNameCharacterCount;
  private route = inject(ActivatedRoute);
  private router = inject(Router);
  private tasksService = inject(TasksService);
  private projectsService = inject(ProjectsService);
  private crumbs = inject(BreadcrumbsService);
  protected config = inject(ConfigService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  protected accessService = inject(AccessService);
  private injector = inject(Injector);
  private host = inject<ElementRef<HTMLElement>>(ElementRef);
  private revealFirstInvalid = injectRevealFirstInvalid();
  private saveArea = viewChild<ElementRef<HTMLElement>>('saveArea');

  access = injectTaskAccess();
  fileSettingsAccess = computed(() => disableFileTaskEditing(this.access(), !!this.task()?.source_repository));
  private project = injectProject();
  protected readonly taskKindOptions = taskKindOptions;

  loading = signal(true);
  loadError = signal<unknown>(null);
  saving = signal(false);
  toggling = signal(false);
  transferring = signal(false);
  protected transferSkippedRows = signal<TransferSkippedRow[]>([]);

  task = signal<TaskResponse | null>(null);
  showTransferDialog = signal(false);
  errorMessage = signal<string | null>(null);
  transferProjectName = '';
  transferError = signal<string | null>(null);
  transferTargetProjectOptions = signal<{ label: string; value: string }[]>([]);

  showCopyTaskToBranchDialog = signal(false);
  copyRequestInFlight = signal(false);
  duplicateTaskDialogErrorMessage = signal<string | null>(null);
  duplicateDialogSubmitTried = signal(false);
  copiedTaskForm = { display_name: '', name: '', branch: '' };
  protected copiedTaskNameAvailability = nameAvailability(
    (name) => this.tasksService.checkTaskNameAvailable(this.projectName, name),
    RESERVED_TASK_NAMES,
  );
  hasCreateTaskPermission = computed(() => this.task()?.permissions.includes('createTask') ?? false);
  showsTaskKindChoice = computed(
    () => (this.project()?.enable_nix_channels ?? false) || this.task()?.kind === 'build_and_publish_channel',
  );

  projectName = '';
  taskName = '';
  deleteCompletedEvaluationsBeforeDate = '';
  breadcrumb = computed(() => this.crumbs.taskSettings(this.projectName, this.taskName));

  formData: TaskForm = {
    display_name: '',
    description: '',
    wildcard: '',
    keep_evaluations: 30,
    concurrency: 'auto',
    wait_for_workers: false,
    retry_failed_builds: true,
    sign_outputs: true,
    enable_compile_cache: false,
    multi_node_evaluation: false,
    exec_enabled: false,
    only_evaluate: false,
    restrict_evaluation_fetches: false,
    extra_allowed_uri_prefixes: '',
    kind: 'build_only',
    channel_branch: '',
  };
  private savedForm: TaskForm = { ...this.formData };
  readonly unsaved = unsavedChanges(() => this.formData, 'Task Settings');

  get displayNameError(): string | null {
    return this.formData.display_name.trim() ? null : 'Enter a display name.';
  }

  get keepEvaluationsError(): string | null {
    const keep = this.formData.keep_evaluations;
    if (keep === null || String(keep).trim() === '') return 'Enter the number of evaluations to keep.';
    const max = this.config.maxKeepEvaluationsPerTask;
    const aboveServerLimit = max !== null && Number(keep) > max;
    return fieldChecks.positiveInteger(keep) ?? (aboveServerLimit ? `This server can keep at most ${max} evaluations per task.` : null);
  }

  get wildcardError(): string | null {
    return wildcardError(this.formData.wildcard);
  }

  get extraAllowedUriPrefixesError(): string | null {
    return splitLines(this.formData.extra_allowed_uri_prefixes).some((prefix) => /\s/.test(prefix))
      ? 'Remove spaces in each prefix.'
      : null;
  }

  get channelBranchError(): string | null {
    return this.formData.kind === 'build_and_publish_channel' && !this.formData.channel_branch.trim()
      ? 'Enter the branch for the channel.'
      : null;
  }

  get saveBlockedReason(): string | null {
    return this.displayNameError || this.wildcardError || this.keepEvaluationsError || this.extraAllowedUriPrefixesError || this.channelBranchError
      ? 'Fix the marked fields to save.'
      : null;
  }

  protected taskNameAvailability = nameAvailability(
    (name) => this.tasksService.checkTaskNameAvailable(this.projectName, name),
    RESERVED_TASK_NAMES,
  );
  protected renameTask = (name: string) => this.tasksService.updateTask(this.projectName, this.taskName, { name });

  canDeactivate(): boolean | Observable<boolean> {
    return this.unsaved.canLeave();
  }

  afterRenameRememberDisplayNameForBreadcrumbsAndNavigateToNewSettingsUrl(name: string): void {
    const displayName = this.task()?.display_name;
    if (displayName) this.crumbs.rememberTask(this.projectName, name, displayName);
    this.router.navigateByUrl(links.taskPage(this.projectName, name, 'settings'), { replaceUrl: true });
  }

  concurrencyOptions: { label: string; value: ConcurrencyPolicy; disabled?: boolean }[] = [
    { label: 'Auto: abort the running evaluation once the new one builds, keep builds both need', value: 'auto' },
    { label: 'Hard Abort: cancel running evaluation and its in-flight builds', value: 'hard_abort' },
    { label: 'Soft Abort: mark current evaluation aborted, let in-flight builds finish', value: 'soft_abort' },
    { label: 'Skip: keep the running evaluation, discard the new trigger event', value: 'skip' },
    { label: 'All: run a new evaluation alongside the in-flight one', value: 'all' },
  ];

  ngOnInit(): void {
    this.projectName = this.route.snapshot.paramMap.get('project') || '';
    this.taskName = this.route.snapshot.paramMap.get('task') || '';
    this.loadTask();
  }

  loadTask(): void {
    this.loading.set(true);
    this.loadError.set(null);
    this.tasksService.getTaskInfo(this.projectName, this.taskName).subscribe({
      next: (task) => {
        if (task.name === 'build-request') {
          this.router.navigateByUrl(links.task(this.projectName, task.name));
          return;
        }
        this.task.set(task);
        this.crumbs.rememberTask(this.projectName, this.taskName, task.display_name);
        this.formData = {
          display_name: task.display_name,
          description: task.description,
          wildcard: task.wildcard,
          keep_evaluations: task.keep_evaluations,
          concurrency: task.concurrency,
          wait_for_workers: task.wait_for_workers,
          retry_failed_builds: task.retry_failed_builds,
          sign_outputs: task.sign_outputs,
          enable_compile_cache: task.enable_compile_cache,
          multi_node_evaluation: task.multi_node_evaluation,
          exec_enabled: task.exec_enabled,
          only_evaluate: task.only_evaluate,
          restrict_evaluation_fetches: task.restrict_evaluation_fetches,
          extra_allowed_uri_prefixes: task.extra_allowed_uri_prefixes.join('\n'),
          kind: task.kind,
          channel_branch: task.channel_branch ?? '',
        };
        this.savedForm = { ...this.formData };
        this.unsaved.mark();
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.loadError.set(error);
        this.loading.set(false);
      },
    });
  }

  saveSettings(): void {
    if (this.saving() || !this.accessService.isWritable(this.access())) return;
    if (this.saveBlockedReason) {
      this.revealFirstInvalid(() => this.host.nativeElement);
      return;
    }
    const saved = this.savedForm;
    const { extra_allowed_uri_prefixes, kind, channel_branch, ...fields } = this.formData;
    const patch: PatchTaskRequest = Object.fromEntries(
      Object.entries(fields).filter(([key, value]) => saved[key as keyof TaskForm] !== value),
    );
    if (kind !== saved.kind || channel_branch !== saved.channel_branch) {
      patch.kind = kind;
      patch.channel_branch = kind === 'build_and_publish_channel' ? channel_branch.trim() : null;
    }
    if (extra_allowed_uri_prefixes !== saved.extra_allowed_uri_prefixes) {
      patch.extra_allowed_uri_prefixes = splitLines(extra_allowed_uri_prefixes);
    }
    this.saving.set(true);
    this.errorMessage.set(null);
    this.tasksService.updateTask(this.projectName, this.taskName, patch).subscribe({
      next: () => {
        this.saving.set(false);
        this.notify.success('Task settings saved');
        this.loadTask();
      },
      error: (error) => {
        this.errorMessage.set(apiErrorMessage(error, 'Failed to save settings.'));
        this.saving.set(false);
        this.revealSaveResult();
      },
    });
  }

  private revealSaveResult(): void {
    afterNextRender(() => this.saveArea()?.nativeElement.scrollIntoView({ block: 'nearest' }), { injector: this.injector });
  }

  toggleActive(): void {
    const proj = this.task();
    if (!proj) return;

    this.toggling.set(true);
    const activate = !proj.active;
    const action = activate
      ? this.tasksService.activateTask(this.projectName, this.taskName)
      : this.tasksService.deactivateTask(this.projectName, this.taskName);

    action.subscribe({
      next: () => {
        this.toggling.set(false);
        this.notify.success(activate ? 'Task activated' : 'Task deactivated');
        this.task.set({ ...proj, active: activate });
      },
      error: (error: unknown) => {
        this.toggling.set(false);
        this.notify.failure(activate ? 'Failed to activate task' : 'Failed to deactivate task', error);
      },
    });
  }

  openTransferOwnershipDialogAndLoadTargetProjects(): void {
    this.showTransferDialog.set(true);
    this.projectsService.getProjects().subscribe({
      next: (res) => this.transferTargetProjectOptions.set(res.items
        .filter((project) => project.name !== this.projectName && !project.managed)
        .map((project) => entityToPickerOption(project))),
      error: (error: unknown) => this.transferError.set(apiErrorMessage(error, 'Failed to load projects.')),
    });
  }

  onTransferDialogHide(): void {
    if (this.transferSkippedRows().length) this.openMovedTaskAndShowSuccess(this.transferProjectName);
    this.transferProjectName = '';
    this.transferError.set(null);
  }

  transferOwnership(): void {
    const targetProject = this.transferProjectName;
    if (!targetProject) return;
    this.transferring.set(true);
    this.transferError.set(null);
    this.tasksService.transferOwnership(this.projectName, this.taskName, targetProject).subscribe({
      next: (skipped) => {
        this.transferring.set(false);
        this.transferSkippedRows.set(buildTransferSkippedRows(skipped));
        if (this.transferSkippedRows().length) return;
        this.showTransferDialog.set(false);
        this.openMovedTaskAndShowSuccess(targetProject);
      },
      error: (error) => {
        this.transferError.set(apiErrorMessage(error, 'Failed to transfer ownership.'));
        this.transferring.set(false);
      },
    });
  }

  private openMovedTaskAndShowSuccess(targetProject: string): void {
    const targetLabel = this.transferTargetProjectOptions().find((option) => option.value === targetProject)?.label ?? targetProject;
    this.notify.success(`Task transferred to ${targetLabel}`);
    this.router.navigateByUrl(links.task(targetProject, this.taskName));
  }

  openDuplicateTaskDialogWithPrefilledFields(): void {
    const task = this.task();
    this.copiedTaskForm = { display_name: task?.display_name ?? '', name: '', branch: task?.branches.find((branch) => branch !== null) ?? '' };
    this.copiedTaskNameAvailability.reset();
    this.duplicateDialogSubmitTried.set(false);
    this.duplicateTaskDialogErrorMessage.set(null);
    this.showCopyTaskToBranchDialog.set(true);
  }

  get branchError(): string | null {
    return this.duplicateDialogSubmitTried() && !this.copiedTaskForm.branch.trim() ? 'Enter a branch for the new task.' : null;
  }

  sendDuplicateRequestAndNavigateToNewTask(): void {
    if (this.copyRequestInFlight() || this.copiedTaskNameAvailability.blocksSubmit()) return;
    this.duplicateDialogSubmitTried.set(true);
    const { name, display_name } = this.copiedTaskForm;
    const branch = this.copiedTaskForm.branch.trim();
    if (!name || !display_name.trim() || !branch) return;
    this.copyRequestInFlight.set(true);
    this.duplicateTaskDialogErrorMessage.set(null);
    this.tasksService.duplicateTask(this.projectName, this.taskName, { name, display_name: display_name.trim(), branch }).subscribe({
      next: (copy) => {
        this.copyRequestInFlight.set(false);
        this.showCopyTaskToBranchDialog.set(false);
        this.notify.success('Task duplicated');
        this.router.navigateByUrl(links.task(this.projectName, copy.name));
      },
      error: (error: unknown) => {
        this.duplicateTaskDialogErrorMessage.set(apiErrorMessage(error, "Couldn't duplicate the task."));
        this.copyRequestInFlight.set(false);
      },
    });
  }

  deleteTask(): void {
    confirmDeleteWithPublishedSboms(this.confirm, 'task', {
      title: 'Delete task',
      target: formatEntityLabel({ display_name: this.task()?.display_name, name: this.taskName }),
      consequence: 'All evaluations, triggers, actions, and overrides for flake inputs disappear along with the task.',
      isIrreversible: true,
      confirmLabel: 'Delete',
      failure: 'Failed to delete the task.',
    }, (publishedSbomCount) => this.tasksService.deleteTask(this.projectName, this.taskName, publishedSbomCount)).subscribe(() => {
      this.notify.success('Task deleted');
      this.router.navigateByUrl(links.project(this.projectName));
    });
  }

  deleteCompletedEvaluationsCreatedBeforeDate(): void {
    const date = this.deleteCompletedEvaluationsBeforeDate;
    if (!date) return;
    this.confirm.confirm({
      title: 'Delete Old Evaluations',
      target: this.task()?.display_name || this.taskName,
      consequence: `Cleanup runs remove completed evaluations that were created before ${date}, along with their builds and the cached outputs that only they use.`,
      isIrreversible: true,
      confirmLabel: 'Delete',
      failure: 'Failed to delete evaluation',
      action: () => this.tasksService.deleteTaskEvaluationsBeforeDate(this.projectName, this.taskName, new Date(date).toISOString()),
    }).subscribe((count) => {
      this.deleteCompletedEvaluationsBeforeDate = '';
      this.notify.success(`Deleted ${count} evaluations`);
    });
  }
}
