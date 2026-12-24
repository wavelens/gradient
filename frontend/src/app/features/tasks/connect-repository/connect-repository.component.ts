/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, ElementRef, OnInit, computed, inject, signal, viewChild } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { FormsModule } from '@angular/forms';
import { Subscription, defaultIfEmpty, distinctUntilChanged, finalize, map } from 'rxjs';
import { ActivatedRoute, Router, RouterLink } from '@angular/router';
import { links, repositoryUrlParam } from '@shared/routing';
import { createMissingPermissionLoadStateError, isViewerProjectMember } from '@shared/access';
import { accessTo } from '@core/models/access.model';
import { injectProject } from '@core/resolvers/project-access.resolver';
import {
  ButtonComponent,
  CheckboxComponent,
  CopyFieldComponent,
  FormFieldComponent,
  InputDirective,
  LoadStateComponent,
  MessageBannerComponent,
  PageLayoutComponent,
  SelectButtonComponent,
  SelectComponent,
  SettingsSectionComponent,
  SubmitDirective,
} from '@gradient/ui/ui';
import { GitHostConnectionOwner, GitHostConnectionSummary, TaskKind, TaskRepositoryResponse, TriggerConfig } from '@core/models';
import { taskKindOptions } from '../task-kind-options';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { TasksService } from '@core/services/tasks.service';
import { ProjectsService } from '@core/services/projects.service';
import { TriggersService } from '@core/services/triggers.service';
import { ConfigService } from '@core/services/config.service';
import { AuthService } from '@core/services/auth.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NotifyService } from '@core/services/notify.service';
import { apiErrorMessage } from '@core/services/api.service';
import {
  AddRepositoryComponent,
  DEFAULT_WILDCARD,
  NameFieldsComponent,
  fieldChecks,
  firstFieldError,
  injectRevealFirstInvalid,
  nameAvailability,
} from '@shared/forms';
import { WildcardPatternEditorComponent, wildcardError } from '@shared/wildcard';
import { LabelHelpComponent } from '@shared/ui';
import { repositoryUrlError } from '@shared/text/repository-url';
import { slugify } from '@shared/text';
import { repositoryWebUrl } from '@shared/evaluation';
import { repositoryHost, repositoryName } from '@shared/git';
import { GitHostConnectionDialogComponent } from '@shared/git-host-connections/git-host-connection-dialog.component';
import { gitHostConnectionPickerOptions } from '@shared/git-host-connections/git-host-connection-health';
import { TaskRepositoryStatusCheckSummaryComponent } from '@shared/git-host-connections/task-repository-status-check-summary.component';
import { GithubAppInstallLinkComponent } from '@shared/git-host-connections/github-app-install-link.component';
import { AddRepositoryHostButtonComponent } from '@shared/git-host-connections/add-repository-host-button.component';
import { parseInstallationId, waitForConnectionByInstallation } from '@shared/git-host-connections/github-app-installation-connection';
import {
  ConnectRepositoryWizardStep,
  readConnectRepositoryWizardInputFromSessionStorage,
  removeSavedConnectRepositoryWizardInput,
  saveProjectWizardDraftToSessionStorage,
} from '@shared/git-host-connections/connect-repository-wizard-unfinished-input-session-storage';

export const RESERVED_TASK_NAMES = ['build-request'];
const DEFAULT_POLLING_INTERVAL_SECS = 300;
const DEFAULT_NIX_CHANNEL_POLLING_INTERVAL_SECS = 3600;

const STEPS: { id: ConnectRepositoryWizardStep; label: string }[] = [
  { id: 'repository', label: 'Repository' },
  { id: 'git-host', label: 'Git Host' },
  { id: 'access', label: 'Access' },
  { id: 'triggers', label: 'Triggers and Settings' },
];

interface SuggestedTriggerChoice {
  config: TriggerConfig;
  selected: boolean;
}

export function buildTaskCreationTriggersFromWizardChoices(choices: {
  branch: string;
  polling: boolean;
  nix_channel_polling: boolean;
  cron: string;
  suggestions: SuggestedTriggerChoice[];
}): TriggerConfig[] {
  const branch = choices.branch.trim() || null;
  const triggers: TriggerConfig[] = [];
  if (choices.polling) triggers.push({ type: 'polling', interval_secs: DEFAULT_POLLING_INTERVAL_SECS, branch });
  if (choices.nix_channel_polling) triggers.push({ type: 'nix_channel_polling', interval_secs: DEFAULT_NIX_CHANNEL_POLLING_INTERVAL_SECS, branch });
  for (const { config, selected } of choices.suggestions) {
    if (!selected || (config.type !== 'reporter_push' && config.type !== 'reporter_pull_request')) continue;
    triggers.push(branch ? { ...config, branches: [branch] } : config);
  }
  const cron = choices.cron.trim();
  if (cron) triggers.push({ type: 'time', cron, branch });
  return triggers;
}

@Component({
  selector: 'app-connect-repository',
  standalone: true,
  imports: [
    WildcardPatternEditorComponent,
    FormsModule,
    AddRepositoryComponent,
    RouterLink,
    ButtonComponent,
    CheckboxComponent,
    CopyFieldComponent,
    FormFieldComponent,
    InputDirective,
    LoadStateComponent,
    MessageBannerComponent,
    PageLayoutComponent,
    SettingsSectionComponent,
    SubmitDirective,
    NameFieldsComponent,
    LabelHelpComponent,
    SelectComponent,
    SelectButtonComponent,
    GitHostConnectionDialogComponent,
    TaskRepositoryStatusCheckSummaryComponent,
    GithubAppInstallLinkComponent,
    AddRepositoryHostButtonComponent,
  ],
  templateUrl: './connect-repository.component.html',
  styleUrl: './connect-repository.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ConnectRepositoryComponent implements OnInit {
  protected readonly links = links;
  private route = inject(ActivatedRoute);
  private router = inject(Router);
  private tasks = inject(TasksService);
  private projects = inject(ProjectsService);
  private triggers = inject(TriggersService);
  private crumbs = inject(BreadcrumbsService);
  private notify = inject(NotifyService);
  private gitHostConnections = inject(GitHostConnectionsApi);
  private connectionDialog = viewChild(GitHostConnectionDialogComponent);
  private host = inject<ElementRef<HTMLElement>>(ElementRef);
  private revealFirstInvalid = injectRevealFirstInvalid();
  private destroyRef = inject(DestroyRef);
  protected project = injectProject();
  protected readonly config = inject(ConfigService);
  private auth = inject(AuthService);
  protected isInstanceSuperuser = computed(() => !!this.auth.user()?.superuser);
  protected canInstallGithubApp = computed(() => this.access().canEdit && !!this.config.githubAppInstallUrl);

  access = computed(() => accessTo(this.project(), 'createTask'));
  canManageIntegrations = computed(() => accessTo(this.project(), 'manageIntegrations').canEdit);
  missingPermission = computed(() => createMissingPermissionLoadStateError('project', isViewerProjectMember(this.project()), 'createTask'));
  projectName = '';
  fullFormVisible = signal(false);
  private restoredSavedInput = false;
  step = signal<ConnectRepositoryWizardStep>('repository');
  skippedSteps = signal<ReadonlySet<ConnectRepositoryWizardStep>>(new Set());
  steps = computed(() => STEPS.filter((s) => !this.skippedSteps().has(s.id)));
  stepIndex = computed(() => this.steps().findIndex((s) => s.id === this.step()));
  breadcrumb = computed(() => this.crumbs.project(this.projectName, { label: 'Connect repository' }));

  protected names = nameAvailability(
    (name) => this.tasks.checkTaskNameAvailable(this.projectName, name),
    RESERVED_TASK_NAMES,
  );
  form = {
    repository: '',
    display_name: '',
    name: '',
    wildcard: DEFAULT_WILDCARD,
    branch: '',
    polling: true,
    nix_channel_polling: false,
    cron: '',
    exec_enabled: false,
    kind: 'build_only' as TaskKind,
    channel_branch: '',
  };
  protected readonly taskKindOptions = taskKindOptions;
  showsTaskKindChoice = computed(() => this.project()?.enable_nix_channels ?? false);
  channelBranchEdited = false;
  private autofilledDisplayName = '';
  attempted = signal(false);
  creating = signal(false);
  createError = signal<string | null>(null);

  deployKey = signal<string | null>(null);
  testing = signal(false);
  testError = signal<string | null>(null);
  suggestions = signal<SuggestedTriggerChoice[]>([]);

  connectionOwner = computed<GitHostConnectionOwner>(() => ({ type: 'project', name: this.projectName }));
  connections = signal<GitHostConnectionSummary[] | null>(null);
  connectionsError = signal<unknown>(null);
  private connectionsRequest?: Subscription;
  private installationConnectionPoll?: Subscription;
  installationConnectionPending = signal(false);
  installationConnectionFailed = signal(false);
  selectedConnectionId = signal<string | null>(null);
  fittingConnections = computed(() => (this.connections() ?? []).filter((connection) => connection.repository_fit?.fits));
  missingAllowedHostConnection = computed(() => {
    for (const connection of this.connections() ?? []) {
      const host = connection.repository_fit?.missing_allowed_host;
      if (host) return { connection, host };
    }
    return null;
  });
  connectionOptions = computed(() => gitHostConnectionPickerOptions(this.connections() ?? []));
  selectedConnectionRequiringRepositoryGrant = computed(
    () => (this.connections() ?? []).find((connection) => connection.id === this.selectedConnectionId() && connection.owner.type !== 'project') ?? null,
  );
  linkedAccountCanGrantSelectedConnection = computed(() => !!this.selectedConnectionRequiringRepositoryGrant()?.repository_fit?.linked_account_can_grant);
  projectConnectionNames = computed(() =>
    (this.connections() ?? []).filter((connection) => connection.owner.type === 'project').map((connection) => connection.name),
  );
  created = signal<{ name: string; repository: TaskRepositoryResponse | null } | null>(null);

  get repositoryError(): string | null {
    const url = this.form.repository.trim();
    if (!url) return this.attempted() ? 'Enter the repository URL.' : null;
    return firstFieldError(url, fieldChecks.remoteRepository, (value) => repositoryUrlError(String(value)));
  }

  get wildcardError(): string | null {
    const wildcard = this.form.wildcard.trim();
    return wildcard ? wildcardError(wildcard) : null;
  }

  get channelBranchError(): string | null {
    if (!this.publishesChannel() || this.form.channel_branch.trim()) return null;
    return this.attempted() ? 'Enter the branch for the channel.' : null;
  }

  onBranchChange(branch: string): void {
    if (!this.channelBranchEdited) this.form.channel_branch = branch.trim();
  }

  private publishesChannel(): boolean {
    return this.showsTaskKindChoice() && this.form.kind === 'build_and_publish_channel';
  }

  get cronError(): string | null {
    const cron = this.form.cron.trim();
    if (!cron) return null;
    const fields = cron.split(/\s+/).length;
    return fields >= 5 && fields <= 7 ? null : 'Enter 5, 6, or 7 cron fields separated by spaces.';
  }

  usesSsh(): boolean {
    return !/^(https?|git):\/\//.test(this.form.repository.trim());
  }

  ngOnInit(): void {
    this.projectName = this.route.snapshot.paramMap.get('project') ?? '';
    this.loadSavedWizardInputAndReopenSavedStep();
    const installationId = parseInstallationId(this.route.snapshot.queryParamMap.get('installation_id'));
    if (this.step() === 'git-host' && installationId) {
      this.waitForInstallationConnection(installationId);
    }
    this.route.queryParamMap
      .pipe(map((query) => query.get(repositoryUrlParam)), distinctUntilChanged(), takeUntilDestroyed(this.destroyRef))
      .subscribe((repository) => this.showFullFormForRepositoryFromQuery(repository));
  }

  private showFullFormForRepositoryFromQuery(repository: string | null): void {
    if (repository === null) {
      if (this.restoredSavedInput) return;
      this.fullFormVisible.set(false);
      this.step.set('repository');
      this.skippedSteps.set(new Set());
      return;
    }
    if (!this.fullFormVisible()) this.repositoryChanged(repository);
    this.fullFormVisible.set(true);
  }

  private waitForInstallationConnection(installationId: number): void {
    this.installationConnectionPending.set(true);
    this.installationConnectionFailed.set(false);
    this.installationConnectionPoll?.unsubscribe();
    this.installationConnectionPoll = waitForConnectionByInstallation(
      (id) => this.gitHostConnections.approveGitHubAppInstallation(this.projectName, id, true),
      () => this.gitHostConnections.list(this.connectionOwner(), this.form.repository.trim()),
      installationId,
    )
      .pipe(
        defaultIfEmpty(null),
        finalize(() => this.installationConnectionPending.set(false)),
        takeUntilDestroyed(this.destroyRef),
      )
      .subscribe((connection) => {
        if (connection) this.loadConnections(connection.id);
        else this.installationConnectionFailed.set(true);
      });
  }

  saveWizardInputAndStepToSessionStorage(): void {
    saveProjectWizardDraftToSessionStorage({
      project: this.projectName,
      step: this.step(),
      form: { ...this.form },
      selectedConnectionId: this.selectedConnectionId(),
    });
  }

  clearSavedWizardInput(): void {
    removeSavedConnectRepositoryWizardInput();
  }

  private loadSavedWizardInputAndReopenSavedStep(): void {
    const saved = readConnectRepositoryWizardInputFromSessionStorage();
    if (!saved) return;
    removeSavedConnectRepositoryWizardInput();
    if (saved.project !== this.projectName || !this.access().canEdit) return;
    this.form = {
      ...saved.form,
      nix_channel_polling: saved.form.nix_channel_polling ?? false,
      kind: saved.form.kind === 'build_and_publish_channel' ? 'build_and_publish_channel' : 'build_only',
      channel_branch: saved.form.channel_branch ?? '',
    };
    this.channelBranchEdited = this.form.channel_branch !== this.form.branch.trim();
    this.autofilledDisplayName = repositoryName(saved.form.repository) === saved.form.display_name ? saved.form.display_name : '';
    const savedStepIndex = STEPS.findIndex((s) => s.id === saved.step);
    if (savedStepIndex >= 1) this.loadConnections(saved.selectedConnectionId);
    if (savedStepIndex >= 2) this.loadProjectSshDeployKeyIfRepositoryUrlUsesSshAndNoKeyLoaded();
    if (savedStepIndex >= 3) this.fetchSuggestedPushAndPullRequestTriggers();
    this.step.set(saved.step);
    this.restoredSavedInput = true;
    this.fullFormVisible.set(true);
  }

  repositoryChanged(url: string): void {
    this.form.repository = url;
    this.testError.set(null);
    const previous = this.autofilledDisplayName;
    if (this.form.display_name !== previous || this.form.name !== slugify(previous)) return;
    const name = this.repositoryError ? '' : repositoryName(url);
    this.autofilledDisplayName = name;
    this.form.display_name = name;
    this.form.name = slugify(name);
  }

  continueFromRepository(): void {
    if (this.names.blocksSubmit()) return;
    this.attempted.set(true);
    if (!this.form.name || !this.form.display_name || this.repositoryError || this.wildcardError || this.channelBranchError) {
      this.revealFirstInvalid(() => this.host.nativeElement);
      return;
    }
    this.skippedSteps.set(new Set());
    this.step.set('git-host');
    this.loadConnections(null, () => {
      if (this.gitHostStepHasNothingToDecide()) this.skipStep('git-host', () => this.continueFromGitHost());
    });
  }

  private gitHostStepHasNothingToDecide(): boolean {
    const choices = this.connectionOptions().length;
    if (choices === 2 && this.selectedConnectionId() && !this.selectedConnectionRequiringRepositoryGrant()) return true;
    if (choices > 1) return false;
    if (!this.gitHubAccount()) return !this.canManageIntegrations();
    return this.config.githubAppEnabled ? !this.canInstallGithubApp() : !this.isInstanceSuperuser();
  }

  private skipStep(step: ConnectRepositoryWizardStep, continueToNextStep: () => void): void {
    if (this.step() !== step) return;
    this.skippedSteps.update((skipped) => new Set([...skipped, step]));
    continueToNextStep();
  }

  repositoryHostName(): string {
    return repositoryHost(this.form.repository) ?? this.form.repository.trim();
  }

  gitHubAccount(): string | null {
    if (this.repositoryHostName() !== 'github.com') return null;
    const web = repositoryWebUrl(this.form.repository.trim());
    return web ? (new URL(web).pathname.split('/')[1] ?? null) : null;
  }

  loadConnections(selectId: string | null = null, onLoaded?: () => void): void {
    this.connections.set(null);
    this.connectionsError.set(null);
    this.connectionsRequest?.unsubscribe();
    this.connectionsRequest = this.gitHostConnections.list(this.connectionOwner(), this.form.repository.trim()).subscribe({
      next: (list) => {
        this.connections.set(list);
        const fitting = this.fittingConnections();
        const listed = list.some((connection) => connection.id === selectId);
        this.selectedConnectionId.set(listed ? selectId : fitting.length === 1 ? fitting[0].id : null);
        onLoaded?.();
      },
      error: (error: unknown) => this.connectionsError.set(error),
    });
  }

  openCreateConnection(): void {
    this.connectionDialog()?.openCreate({ base_url: this.form.repository.trim() });
  }

  continueFromGitHost(): void {
    this.skippedSteps.update((skipped) => new Set([...skipped].filter((step) => step !== 'access')));
    this.step.set('access');
    this.loadProjectSshDeployKeyIfRepositoryUrlUsesSshAndNoKeyLoaded();
    this.testAccess();
  }

  private loadProjectSshDeployKeyIfRepositoryUrlUsesSshAndNoKeyLoaded(): void {
    if (!this.usesSsh() || this.deployKey() !== null) return;
    this.projects.getSSHKey(this.projectName).subscribe({
      next: (key) => this.deployKey.set(key),
      error: () => this.deployKey.set(null),
    });
  }

  testAccess(): void {
    if (this.testing()) return;
    this.testing.set(true);
    this.testError.set(null);
    this.tasks.testRepositoryCloneAccess(this.projectName, this.form.repository.trim()).subscribe({
      next: () => {
        this.testing.set(false);
        this.skipStep('access', () => this.continueToTriggers());
      },
      error: (error: unknown) => {
        this.testing.set(false);
        this.testError.set(apiErrorMessage(error, "Couldn't test access"));
      },
    });
  }

  continueToTriggers(): void {
    this.step.set('triggers');
    this.fetchSuggestedPushAndPullRequestTriggers();
  }

  private fetchSuggestedPushAndPullRequestTriggers(): void {
    this.triggers.getSuggestedPushAndPullRequestTriggerConfigs(this.projectName, this.form.repository.trim()).subscribe({
      next: (configs) => this.suggestions.set(configs.map((config) => ({ config, selected: false }))),
      error: () => this.suggestions.set([]),
    });
  }

  suggestionLabel(config: TriggerConfig): string {
    const repository = this.form.repository.trim();
    return config.type === 'reporter_pull_request' ? `Build pull requests from ${repository}` : `Build pushes from ${repository}`;
  }

  toggleSuggestion(index: number, selected: boolean): void {
    this.suggestions.update((list) => list.map((choice, i) => (i === index ? { ...choice, selected } : choice)));
  }

  back(): void {
    const previous = this.steps()[this.stepIndex() - 1];
    if (!previous) return;
    this.step.set(previous.id);
  }

  createTaskWithTriggersAndOpenTask(): void {
    if (this.creating() || this.cronError) return;
    this.creating.set(true);
    this.createError.set(null);
    this.tasks
      .createTask(this.projectName, {
        name: this.form.name,
        display_name: this.form.display_name,
        description: '',
        repository: this.form.repository.trim(),
        wildcard: this.form.wildcard.trim() || DEFAULT_WILDCARD,
        exec_enabled: this.form.exec_enabled,
        triggers: buildTaskCreationTriggersFromWizardChoices({ ...this.form, suggestions: this.suggestions() }),
        ...(this.selectedConnectionId() === null ? {} : { git_host_connection: this.selectedConnectionId() || null }),
        ...(this.publishesChannel() ? { kind: this.form.kind, channel_branch: this.form.channel_branch.trim() } : {}),
      })
      .subscribe({
        next: (task) => {
          this.creating.set(false);
          this.clearSavedWizardInput();
          this.notify.success('Task created');
          this.created.set({ name: task.name, repository: null });
          this.tasks.getRepository(this.projectName, task.name).subscribe({
            next: (repository) => this.created.set({ name: task.name, repository }),
            error: () => this.router.navigateByUrl(links.task(this.projectName, task.name)),
          });
        },
        error: (error: unknown) => {
          this.creating.set(false);
          this.createError.set(apiErrorMessage(error, "Couldn't create task"));
        },
      });
  }
}
