/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, OnInit, inject, signal, computed, ChangeDetectionStrategy } from '@angular/core';
import { CommonModule } from '@angular/common';
import { ActivatedRoute, Router, RouterModule } from '@angular/router';
import { FormsModule } from '@angular/forms';
import { finalize, type Observable } from 'rxjs';
import { TriggersService } from '@core/services/triggers.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NotifyService } from '@core/services/notify.service';
import { apiErrorMessage } from '@core/services/api.service';
import { ConfirmService } from '@shared/confirm';
import {
  BadgeComponent,
  ButtonComponent,
  CheckboxComponent,
  CopyFieldComponent,
  DialogComponent,
  FormFieldComponent,
  IconComponent,
  InputDirective,
  LoadStateComponent,
  MessageBannerComponent,
  PageLayoutComponent,
  SelectComponent,
  SettingsSectionComponent,
  TooltipDirective,
} from '@gradient/ui/ui';
import { LabelHelpComponent } from '@shared/ui';
import { WritableDirective, ItemSettingsButtonComponent, SettingsAccessStateBadgeComponent, AccessService, isViewerProjectMember, requestIfProjectMember, TaskRepositoryBannerComponent, disableFileTaskEditing } from '@shared/access';
import { injectTaskAccess, injectTaskAccessData, injectTaskAccessTo } from '@core/resolvers/inject-access';
import {
  TriggerType,
  TriggerOut,
  TriggerConfig,
  ChangedFilePathFilter,
  CreateTriggerRequest,
  FireOutcome,
  UpdateTriggerRequest,
  TaskRepositoryResponse,
} from '@core/models';
import { CurrentTimeSignal, RelativeTimePipe } from '@shared/text';
import { links } from '@shared/routing';
import { injectProject } from '@core/resolvers/project-access.resolver';
import { TasksService } from '@core/services/tasks.service';
import { TaskRepositoryStatusCheckSummaryComponent } from '@shared/git-host-connections/task-repository-status-check-summary.component';
import { dialogFormChangesSinceOpen, splitList } from '@shared/forms';
import { getCiTriggerTypeLabel, getNextPollTime, nextPollText } from '@shared/evaluation';
import { ConfigService } from '@core/services/config.service';
import { cronExpressionToPlainEnglish } from './cron-expression-description';
import { TaskSettingsNavigationComponent } from '../task-settings-navigation/task-settings-navigation.component';

interface Option<T> {
  label: string;
  value: T;
  disabled?: boolean;
}

interface TriggerFormState {
  type: TriggerType;
  active: boolean;
  interval_secs: number | null;
  branch: string;
  branches: string;
  tags: string;
  releases_only: boolean;
  include_flake_inputs: boolean;
  actions: string;
  require_approval: boolean;
  word: string;
  cron: string;
  include_paths: string;
  exclude_paths: string;
}

const DEFAULT_FORM: TriggerFormState = {
  type: 'polling',
  active: true,
  interval_secs: 300,
  branch: '',
  branches: '',
  tags: '',
  releases_only: false,
  include_flake_inputs: false,
  actions: '',
  require_approval: true,
  word: '',
  cron: '',
  include_paths: '',
  exclude_paths: '',
};

const secondsInOneHour = 3600;

const ALL_TASK_TRIGGER_TYPES = ['polling', 'reporter_push', 'reporter_pull_request', 'reporter_pull_request_comment', 'time', 'post_request'] as const;

const TRIGGER_WORD_PATTERN = /^[A-Za-z0-9._-]{1,64}$/;

function getPollingIntervalSecondsOrDefault(trigger: TriggerOut): number {
  return (trigger.config as { interval_secs?: number }).interval_secs ?? 300;
}

function getPathFilterSummaryParts(filter: ChangedFilePathFilter): string[] {
  const parts: string[] = [];
  if (filter.include_paths?.length) parts.push(`include paths: ${filter.include_paths.join(', ')}`);
  if (filter.exclude_paths?.length) parts.push(`exclude paths: ${filter.exclude_paths.join(', ')}`);
  return parts;
}

function describeFireOutcome(outcome: FireOutcome): { text: string; evaluationId?: string } {
  switch (outcome.outcome) {
    case 'Created':
      return { text: 'Evaluation queued', evaluationId: outcome.evaluation_id };
    case 'InputUpdateStarted':
      return { text: 'Input update started', evaluationId: outcome.evaluation_ids[0] };
    case 'SkippedConcurrency':
      return { text: 'Nothing started: an evaluation is still in progress' };
    case 'InputUpdateRunning':
      return { text: 'Nothing started: an input update is still in progress' };
    case 'SkippedSameCommit':
      return { text: 'Nothing started: commit already evaluated' };
  }
}

@Component({
  selector: 'app-task-triggers',
  standalone: true,
  imports: [
    TaskSettingsNavigationComponent,
    SettingsAccessStateBadgeComponent,
    RelativeTimePipe,
    LabelHelpComponent,
    CommonModule,
    RouterModule,
    FormsModule,
    DialogComponent,
    ButtonComponent,
    InputDirective,
    SelectComponent,
    CheckboxComponent,
    CopyFieldComponent,
    LoadStateComponent,
    WritableDirective,
    ItemSettingsButtonComponent,
    IconComponent,
    PageLayoutComponent,
    FormFieldComponent,
    BadgeComponent,
    TooltipDirective,
    MessageBannerComponent,
    SettingsSectionComponent,
    TaskRepositoryStatusCheckSummaryComponent,
    TaskRepositoryBannerComponent,
  ],
  templateUrl: './task-triggers.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './task-triggers.component.scss',
})
export class TaskTriggersComponent implements OnInit {
  protected readonly links = links;
  private route = inject(ActivatedRoute);
  private router = inject(Router);
  private triggersService = inject(TriggersService);
  private tasks = inject(TasksService);
  private crumbs = inject(BreadcrumbsService);
  private accessSvc = inject(AccessService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  private clock = inject(CurrentTimeSignal);
  protected serverConfig = inject(ConfigService);

  private taskAccess = injectTaskAccess();
  protected taskAccessData = injectTaskAccessData();
  viewerIsProjectMember = computed(() => isViewerProjectMember(this.taskAccessData()?.task));
  access = injectTaskAccessTo('manageTriggers');
  private definedInRepo = computed(() => !!this.taskAccessData()?.task.source_repository);
  fileTriggerAccess = computed(() => disableFileTaskEditing(this.access(), this.definedInRepo()));
  createPostTriggerLabel = computed(() => (this.definedInRepo() ? 'New POST Request Trigger' : 'New Trigger'));

  rowBusy = computed(
    () => this.firingId() !== null || this.makingDefaultId() !== null || this.triggerIdWithSecretBeingReplaced() !== null,
  );

  triggerAccess = computed(() => this.accessSvc.triggerAccess(this.taskAccess()));

  triggerRowDisabled = computed(
    () =>
      this.firingId() !== null ||
      this.accessSvc.shouldDisableInput(this.triggerAccess()),
  );

  loading = signal(true);
  loadError = signal<unknown>(null);
  saving = signal(false);
  makingDefaultId = signal<string | null>(null);
  triggerIdWithSecretBeingReplaced = signal<string | null>(null);
  firingId = signal<string | null>(null);
  manualTriggerResult = signal<{ triggerId: string; outcome: FireOutcome } | null>(null);
  protected readonly describeFireOutcome = describeFireOutcome;

  projectName = '';
  taskName = '';
  breadcrumb = computed(() => this.crumbs.taskSettings(this.projectName, this.taskName));

  triggers = signal<TriggerOut[]>([]);
  editingTrigger = signal<TriggerOut | null>(null);
  showCreateDialog = signal(false);
  showEditDialog = signal(false);
  createdTriggerWithOneTimeSecret = signal<{ url: string; secret: string } | null>(null);
  error = signal<string | null>(null);

  private suggestions = signal<TriggerConfig[]>([]);
  repository = signal<TaskRepositoryResponse | null>(null);
  missingTriggerConfigSuggestions = computed(() =>
    this.suggestions().filter((suggestion) =>
      !this.triggers().some((t) => t.type === suggestion.type),
    ),
  );
  activePollingTriggerThatChecksMoreOftenThanHourlyAfterPushTriggerHasFired = computed(() => {
    const active = this.triggers().filter((t) => t.active);
    if (!active.some((t) => t.type === 'reporter_push' && t.last_fired_at)) return null;
    return active.find((t) => t.type === 'polling' && getPollingIntervalSecondsOrDefault(t) < secondsInOneHour) ?? null;
  });

  form: TriggerFormState = { ...DEFAULT_FORM };
  submitAttempted = signal(false);
  readonly triggerFormChanges = dialogFormChangesSinceOpen(() => this.form);

  readonly typeLabel = getCiTriggerTypeLabel;
  private resolvedProject = injectProject();
  nixChannelsEnabled = computed(() => this.resolvedProject()?.enable_nix_channels ?? false);
  private readonly triggerTypeOptions: Option<TriggerType>[] = ALL_TASK_TRIGGER_TYPES
    .map((value) => ({ label: getCiTriggerTypeLabel(value), value }));
  private readonly nixChannelTypeOptions: Option<TriggerType>[] = [
    ...this.triggerTypeOptions,
    { label: getCiTriggerTypeLabel('nix_channel_polling'), value: 'nix_channel_polling' },
  ];

  get typeOptions(): Option<TriggerType>[] {
    if (this.definedInRepo()) return this.triggerTypeOptions.filter((option) => option.value === 'post_request');
    return this.nixChannelsEnabled() || this.form.type === 'nix_channel_polling' ? this.nixChannelTypeOptions : this.triggerTypeOptions;
  }

  ngOnInit(): void {
    this.projectName = this.route.snapshot.paramMap.get('project') || '';
    this.taskName = this.route.snapshot.paramMap.get('task') || '';
    this.loadTriggers();
    this.loadSuggestions();
    this.loadRepository();
    this.openCreateDialogFromLink();
  }

  private openCreateDialogFromLink(): void {
    const query = this.route.snapshot.queryParamMap;
    const type = this.typeOptions.find((option) => option.value === query.get('new_trigger'))?.value;
    if (!type) return;
    void this.router.navigate([], { relativeTo: this.route, queryParams: { new_trigger: null, branches: null, tags: null }, queryParamsHandling: 'merge', replaceUrl: true });
    const access = this.access();
    if (!access?.canEdit || access.managed) return;
    this.startCreate(type);
    const branches = query.get('branches') ?? '';
    Object.assign(this.form, type === 'polling' ? { branch: branches } : { branches, tags: query.get('tags') ?? '' });
    this.triggerFormChanges.mark();
  }

  private loadRepository(): void {
    requestIfProjectMember(this.taskAccessData()?.task, () => this.tasks.getRepository(this.projectName, this.taskName)).subscribe({
      next: (repository) => this.repository.set(repository),
      error: () => this.repository.set(null),
    });
  }

  loadTriggers(): void {
    this.loading.set(true);
    this.loadError.set(null);
    requestIfProjectMember(this.taskAccessData()?.task, () => this.triggersService.list(this.projectName, this.taskName)).subscribe({
      next: (list) => {
        this.triggers.set([...list].sort((a, b) => a.created_at.localeCompare(b.created_at) || a.id.localeCompare(b.id)));
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.loadError.set(error);
        this.loading.set(false);
      },
    });
  }

  private loadSuggestions(): void {
    const repository = this.taskAccessData()?.task.repository;
    if (!this.viewerIsProjectMember() || !repository) return;
    this.triggersService.getSuggestedPushAndPullRequestTriggerConfigs(this.projectName, repository).subscribe({
      next: (list) => this.suggestions.set(list),
      error: () => {},
    });
  }

  get intervalError(): string | null {
    const interval = this.form.interval_secs;
    return interval !== null && /^\d+$/.test(String(interval)) && interval >= 1
      ? null
      : 'Enter an integer of at least 1 second.';
  }

  get triggerWordError(): string | null {
    return TRIGGER_WORD_PATTERN.test(this.form.word.trim()) ? null : 'Use 1 to 64 letters, digits, -, _ or .';
  }

  get cronError(): string | null {
    const cron = this.form.cron.trim();
    if (!cron) return 'Enter a cron expression.';
    const fields = cron.split(/\s+/).length;
    return fields >= 5 && fields <= 7
      ? null
      : 'Enter 5, 6, or 7 fields, each separated by a space. The 5 fields are minute, hour, day of month, month, and day of week. Use a 6th field at the start to set seconds. Use a 7th field at the end to set year.';
  }

  get cronScheduleDescription(): string | null {
    return cronExpressionToPlainEnglish(this.form.cron);
  }

  private get formError(): string | null {
    switch (this.form.type) {
      case 'polling':
      case 'nix_channel_polling':
        return this.intervalError;
      case 'reporter_push':
      case 'reporter_pull_request':
      case 'post_request':
        return null;
      case 'reporter_pull_request_comment':
        return this.triggerWordError;
      case 'time':
        return this.cronError;
    }
  }

  submitForm(): void {
    if (this.editingTrigger()) this.saveEdit();
    else this.saveCreate();
  }

  startCreate(type: TriggerType = this.definedInRepo() ? 'post_request' : DEFAULT_FORM.type): void {
    this.form = { ...DEFAULT_FORM };
    this.selectType(type);
    this.triggerFormChanges.mark();
    this.error.set(null);
    this.submitAttempted.set(false);
    this.editingTrigger.set(null);
    this.showCreateDialog.set(true);
  }

  selectType(type: TriggerType): void {
    if (this.form.type === type) return;
    this.form.type = type;
    this.form.interval_secs = type === 'nix_channel_polling' ? secondsInOneHour : DEFAULT_FORM.interval_secs;
  }

  startEdit(trigger: TriggerOut): void {
    const cfg = trigger.config as any;
    this.form = {
      type: trigger.type,
      active: trigger.active,
      interval_secs: cfg.interval_secs ?? 300,
      branch: cfg.branch ?? '',
      branches: (cfg.branches ?? []).join(', '),
      tags: (cfg.tags ?? []).join(', '),
      releases_only: cfg.releases_only ?? false,
      include_flake_inputs: cfg.include_flake_inputs ?? false,
      actions: (cfg.actions ?? []).join(', '),
      require_approval: cfg.require_approval ?? true,
      word: cfg.word ?? '',
      cron: cfg.cron ?? '',
      include_paths: (cfg.include_paths ?? []).join(', '),
      exclude_paths: (cfg.exclude_paths ?? []).join(', '),
    };
    this.triggerFormChanges.mark();
    this.error.set(null);
    this.submitAttempted.set(false);
    this.editingTrigger.set(trigger);
    this.showEditDialog.set(true);
  }

  cancelEdit(): void {
    this.showCreateDialog.set(false);
    this.showEditDialog.set(false);
    this.editingTrigger.set(null);
    this.error.set(null);
  }

  private buildChangedFilePathFilter(): ChangedFilePathFilter {
    const filter: ChangedFilePathFilter = {};
    const includePaths = splitList(this.form.include_paths);
    const excludePaths = splitList(this.form.exclude_paths);
    if (includePaths.length) filter.include_paths = includePaths;
    if (excludePaths.length) filter.exclude_paths = excludePaths;
    return filter;
  }

  private buildConfig(): object {
    const branch = this.form.branch?.trim() || null;
    switch (this.form.type) {
      case 'polling':
        return { type: 'polling', interval_secs: Number(this.form.interval_secs), branch, ...this.buildChangedFilePathFilter() } as TriggerConfig;
      case 'reporter_push': {
        const cfg: any = { type: 'reporter_push', ...this.buildChangedFilePathFilter() };
        const branches = splitList(this.form.branches);
        const tags = splitList(this.form.tags);
        if (branches.length) cfg.branches = branches;
        if (tags.length) cfg.tags = tags;
        if (this.form.releases_only) cfg.releases_only = true;
        if (this.form.include_flake_inputs) cfg.include_flake_inputs = true;
        return cfg;
      }
      case 'reporter_pull_request': {
        const cfg: any = { type: 'reporter_pull_request', ...this.buildChangedFilePathFilter() };
        const branches = splitList(this.form.branches);
        const actions = splitList(this.form.actions);
        if (branches.length) cfg.branches = branches;
        cfg.actions = actions;
        cfg.require_approval = this.form.require_approval !== false;
        return cfg;
      }
      case 'reporter_pull_request_comment': {
        const branches = splitList(this.form.branches);
        return { type: 'reporter_pull_request_comment', word: this.form.word.trim(), ...(branches.length ? { branches } : {}) } as TriggerConfig;
      }
      case 'time':
        return { type: 'time', cron: this.form.cron.trim(), branch } as TriggerConfig;
      case 'post_request':
        return { type: 'post_request', branch, ...this.buildChangedFilePathFilter() } as TriggerConfig;
      case 'nix_channel_polling':
        return { type: 'nix_channel_polling', interval_secs: Number(this.form.interval_secs), branch } as TriggerConfig;
    }
  }

  saveCreate(): void {
    if (this.saving()) return;
    this.submitAttempted.set(true);
    if (this.formError) return;
    this.saving.set(true);
    this.error.set(null);
    const body: CreateTriggerRequest = {
      config: this.buildConfig() as any,
      active: this.form.active,
    };
    this.triggersService.create(this.projectName, this.taskName, body).subscribe({
      next: (saved) => {
        this.saving.set(false);
        this.showCreateDialog.set(false);
        this.notify.success('Trigger created');
        this.openTriggerSecretDialogIfGeneratedSecretPresent(saved);
        this.loadTriggers();
      },
      error: (err) => {
        this.error.set(apiErrorMessage(err, 'Failed to create trigger.'));
        this.saving.set(false);
      },
    });
  }

  saveEdit(): void {
    const target = this.editingTrigger();
    if (!target || this.saving()) return;
    this.submitAttempted.set(true);
    if (this.formError) return;
    if (!this.triggerFormChanges.changed()) {
      this.cancelEdit();
      return;
    }
    this.saving.set(true);
    this.error.set(null);
    const body: UpdateTriggerRequest = {
      config: this.buildConfig() as any,
      active: this.form.active,
    };
    this.triggersService.update(this.projectName, this.taskName, target.id, body).subscribe({
      next: (saved) => {
        this.saving.set(false);
        this.showEditDialog.set(false);
        this.editingTrigger.set(null);
        this.notify.success('Trigger saved');
        this.openTriggerSecretDialogIfGeneratedSecretPresent(saved);
        this.loadTriggers();
      },
      error: (err) => {
        this.error.set(apiErrorMessage(err, 'Failed to update trigger.'));
        this.saving.set(false);
      },
    });
  }

  deleteTrigger(trigger: TriggerOut): void {
    this.confirm.confirm({
      title: 'Delete Trigger',
      target: `${this.typeLabel(trigger.type)}: ${this.configSummary(trigger)}`,
      consequence: "Evaluations no longer start from this trigger. You can't undo this.",
      confirmLabel: 'Delete',
      failure: 'Failed to delete the trigger.',
      action: () => this.triggersService.delete(this.projectName, this.taskName, trigger.id),
    }).subscribe(() => {
      this.notify.success('Trigger deleted');
      this.loadTriggers();
    });
  }

  replaceTriggerSecretAndOpenNewSecretDialog(trigger: TriggerOut): void {
    const replace = () => this.triggersService.replacePostRequestTriggerSecret(this.projectName, this.taskName, trigger.id);
    const request = trigger.has_secret
      ? this.confirm.confirm({
        title: 'Replace Secret',
        target: `${this.typeLabel(trigger.type)}: ${trigger.post_request_url ?? ''}`,
        consequence: 'Requests that use the current secret no longer start this trigger.',
        confirmLabel: 'Replace',
        failure: 'Failed to replace the secret.',
        action: replace,
      })
      : this.replaceSecretAndMarkTriggerBusy(trigger.id, replace);
    request.subscribe({
      next: (saved) => {
        this.openTriggerSecretDialogIfGeneratedSecretPresent(saved);
        this.loadTriggers();
      },
      error: (error: unknown) => this.notify.failure('Failed to replace secret', error),
    });
  }

  private replaceSecretAndMarkTriggerBusy(id: string, replace: () => Observable<TriggerOut>): Observable<TriggerOut> {
    this.triggerIdWithSecretBeingReplaced.set(id);
    return replace().pipe(finalize(() => this.triggerIdWithSecretBeingReplaced.set(null)));
  }

  private openTriggerSecretDialogIfGeneratedSecretPresent(saved: TriggerOut): void {
    if (!saved.generated_secret) return;
    this.createdTriggerWithOneTimeSecret.set({ url: saved.post_request_url ?? '', secret: saved.generated_secret });
  }

  setPollingTriggerToHourly(trigger: TriggerOut): void {
    const config: TriggerConfig = { ...(trigger.config as { branch?: string | null }), type: 'polling', interval_secs: secondsInOneHour };
    this.triggersService.update(this.projectName, this.taskName, trigger.id, { config }).subscribe({
      next: () => {
        this.notify.success('Trigger saved');
        this.loadTriggers();
      },
      error: (error: unknown) => this.notify.failure("Couldn't save trigger", error),
    });
  }

  createTriggerFromSuggestedConfig(config: TriggerConfig): void {
    this.triggersService.create(this.projectName, this.taskName, { config, active: true }).subscribe({
      next: () => {
        this.notify.success('Trigger created');
        this.loadTriggers();
      },
      error: (error: unknown) => this.notify.failure("Couldn't create trigger", error),
    });
  }

  nextPoll(trigger: TriggerOut): string | null {
    return nextPollText(getNextPollTime(trigger, this.serverConfig.minPollIntervalSecs), this.clock.currentTimeMilliseconds());
  }

  makeDefault(id: string): void {
    this.makingDefaultId.set(id);
    this.triggersService.setDefault(this.projectName, this.taskName, id).subscribe({
      next: () => {
        this.makingDefaultId.set(null);
        this.loadTriggers();
      },
      error: (error: unknown) => {
        this.makingDefaultId.set(null);
        this.notify.failure("Couldn't make trigger the default", error);
      },
    });
  }

  fireNow(id: string): void {
    this.firingId.set(id);
    this.manualTriggerResult.set(null);
    this.triggersService.fireNow(this.projectName, this.taskName, id).subscribe({
      next: (outcome) => {
        this.firingId.set(null);
        this.manualTriggerResult.set({ triggerId: id, outcome });
        this.loadTriggers();
      },
      error: (error: unknown) => {
        this.firingId.set(null);
        this.notify.failure('Failed to fire trigger', error);
      },
    });
  }

  configSummary(trigger: TriggerOut): string {
    const cfg = trigger.config as any;
    switch (trigger.type) {
      case 'polling': {
        let summary = `every ${this.formatSeconds(this.effectivePollInterval(getPollingIntervalSecondsOrDefault(trigger)))}`;
        if (cfg.branch) summary += `, branch ${cfg.branch}`;
        return [summary, ...getPathFilterSummaryParts(cfg)].join(', ');
      }
      case 'reporter_push': {
        const parts: string[] = [];
        if (cfg.branches?.length) parts.push(`branches: ${cfg.branches.join(', ')}`);
        if (cfg.tags?.length) parts.push(`tags: ${cfg.tags.join(', ')}`);
        if (cfg.releases_only) parts.push('releases only');
        if (cfg.include_flake_inputs) parts.push('flake input');
        parts.push(...getPathFilterSummaryParts(cfg));
        return parts.join(' / ');
      }
      case 'reporter_pull_request': {
        const parts: string[] = [];
        if (cfg.branches?.length) parts.push(`branches: ${cfg.branches.join(', ')}`);
        if (cfg.actions?.length) parts.push(`actions: ${cfg.actions.join(', ')}`);
        if (cfg.require_approval === false) parts.push('approval gate off');
        parts.push(...getPathFilterSummaryParts(cfg));
        return parts.join(' / ');
      }
      case 'reporter_pull_request_comment': {
        const command = `/gradient trigger ${cfg.word}`;
        return cfg.branches?.length ? `${command} / branches: ${cfg.branches.join(', ')}` : command;
      }
      case 'time': {
        const cron = cfg.cron ?? '';
        const description = cronExpressionToPlainEnglish(cron);
        const schedule = description ? `${description} (${cron})` : cron;
        return cfg.branch ? `${schedule}, branch ${cfg.branch}` : schedule;
      }
      case 'post_request':
        return [...(cfg.branch ? [`branch ${cfg.branch}`] : []), ...getPathFilterSummaryParts(cfg)].join(', ');
      case 'nix_channel_polling': {
        const summary = `every ${this.formatSeconds(this.effectivePollInterval(cfg.interval_secs ?? secondsInOneHour))}`;
        return cfg.branch ? `${summary}, branch ${cfg.branch}` : summary;
      }
    }
  }

  private effectivePollInterval(secs: number): number {
    return Math.max(secs, this.serverConfig.minPollIntervalSecs);
  }

  private formatSeconds(secs: number): string {
    if (secs < 60) return `${secs}s`;
    const m = Math.floor(secs / 60);
    if (m < 60) return `${m} min`;
    const h = Math.floor(m / 60);
    return m % 60 ? `${h}h ${m % 60} min` : `${h}h`;
  }

}
