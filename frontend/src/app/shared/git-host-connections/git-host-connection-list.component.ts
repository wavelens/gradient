/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, Injector, OnInit, afterNextRender, computed, inject, input, signal, viewChild } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute, RouterLink } from '@angular/router';
import { finalize } from 'rxjs';
import {
  BadgeComponent,
  ButtonComponent,
  CheckboxComponent,
  CopyFieldComponent,
  EmptyStateComponent,
  FormFieldComponent,
  LoadStateComponent,
  MenuComponent,
  type MenuItem,
  SelectComponent,
  type SelectOption,
} from '@gradient/ui/ui';
import {
  AccessState,
  AutoAddedTaskDefaults,
  GitHostConnectionOwner,
  GitHostConnectionSummary,
  GitHostConnectionTaskResponse,
  GitHostType,
  getGitHostConnectionOwnerReadableText,
  isSameGitHostConnectionOwner,
} from '@core/models';
import { WildcardPatternEditorComponent, wildcardError } from '@shared/wildcard';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { NotifyService } from '@core/services/notify.service';
import { ProjectsService } from '@core/services/projects.service';
import { ConfirmService } from '@shared/confirm';
import { AccessService } from '@shared/access/access.service';
import { ItemSettingsButtonComponent } from '@shared/access/item-settings-button.component';
import { IncomingDeliveriesComponent, deliveryBadgeSeverity, deliverySummary, gitHostLabel } from '@shared/git';
import { links } from '@shared/routing';
import { CurrentTimeSignal, RelativeTimePipe } from '@shared/text';
import { formatEntityLabel } from '@shared/ui';
import { GitHostConnectionDialogComponent } from './git-host-connection-dialog.component';
import { accessTokenState, gitHostConnectionHost, refusedSignatureNewerThanLastDelivery } from './git-host-connection-health';
import { GitHostOAuthReturnBannerComponent } from './git-host-oauth-return-banner.component';
import { buildOAuthSignInUrl, isConnectionSameOriginAsOAuthApp } from './git-host-oauth-sign-in.component';
import { ConfigService } from '@core/services/config.service';
import { RepositoryGrantsComponent } from './repository-grants.component';

export interface AutoAddTaskDefaultsForm {
  wildcard: string;
  reportStatus: boolean;
  push: boolean;
  pullRequest: boolean;
}

export function buildDefaultsFromForm(current: AutoAddedTaskDefaults, form: AutoAddTaskDefaultsForm): AutoAddedTaskDefaults {
  const others = current.triggers.filter((trigger) => trigger.type !== 'reporter_push' && trigger.type !== 'reporter_pull_request');
  const keep = (type: 'reporter_push' | 'reporter_pull_request') => current.triggers.find((trigger) => trigger.type === type) ?? { type };
  return {
    wildcard: form.wildcard.split(',').map((pattern) => pattern.trim()),
    report_status: form.reportStatus,
    triggers: [...(form.push ? [keep('reporter_push')] : []), ...(form.pullRequest ? [keep('reporter_pull_request')] : []), ...others],
  };
}

@Component({
  selector: 'app-git-host-connection-list',
  standalone: true,
  imports: [
    WildcardPatternEditorComponent,
    FormsModule,
    RouterLink,
    BadgeComponent,
    ButtonComponent,
    CheckboxComponent,
    CopyFieldComponent,
    EmptyStateComponent,
    FormFieldComponent,
    LoadStateComponent,
    MenuComponent,
    RelativeTimePipe,
    SelectComponent,
    IncomingDeliveriesComponent,
    GitHostConnectionDialogComponent,
    GitHostOAuthReturnBannerComponent,
    RepositoryGrantsComponent,
    ItemSettingsButtonComponent,
  ],
  templateUrl: './git-host-connection-list.component.html',
  styleUrl: './git-host-connection-list.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class GitHostConnectionListComponent implements OnInit {
  private api = inject(GitHostConnectionsApi);
  private notify = inject(NotifyService);
  private projects = inject(ProjectsService);
  private confirm = inject(ConfirmService);
  private route = inject(ActivatedRoute);
  private injector = inject(Injector);
  private clock = inject(CurrentTimeSignal);
  private oauthApp = inject(ConfigService).giteaOauthAppConfig;
  protected accessService = inject(AccessService);
  private dialog = viewChild.required(GitHostConnectionDialogComponent);

  gitHostConnectionOwner = input.required<GitHostConnectionOwner>();
  access = input.required<AccessState>();
  gitHostTypes = input<readonly GitHostType[] | null>(null);
  showsEmptyState = input(true);
  isNewConnectionButtonPrimary = input(true);

  protected readonly gitHostLabel = gitHostLabel;
  protected readonly ownerText = getGitHostConnectionOwnerReadableText;
  protected readonly deliverySummary = deliverySummary;
  protected readonly refusedSignatureNewerThanLastDelivery = refusedSignatureNewerThanLastDelivery;
  protected readonly deliveryBadgeSeverity = deliveryBadgeSeverity;
  protected readonly host = gitHostConnectionHost;
  protected readonly links = links;

  connections = signal<GitHostConnectionSummary[]>([]);
  loading = signal(true);
  loadError = signal<unknown>(null);
  deliveriesShownFor = signal<string | null>(null);
  tasksShownFor = signal<string | null>(null);
  tasks = signal<GitHostConnectionTaskResponse[] | null>(null);
  testingId = signal<string | null>(null);
  linkedId = signal<string | null>(null);
  menuItems = signal<MenuItem[]>([]);
  expandedRepositoryGrantsConnectionId = signal<string | null>(null);
  projectSelectOptions = signal<SelectOption[] | null>(null);
  updatingConnectionId = signal<string | null>(null);
  openAutoAddTaskDefaultsConnectionId = signal<string | null>(null);
  autoAddTaskDefaultsFormValues: AutoAddTaskDefaultsForm = { wildcard: '', reportStatus: true, push: true, pullRequest: true };

  writable = computed(() => this.accessService.isWritable(this.access()));
  private shownConnections = computed(() => {
    const types = this.gitHostTypes();
    return types ? this.connections().filter((c) => types.includes(c.git_host_type as GitHostType)) : this.connections();
  });
  ownConnections = computed(() => this.shownConnections().filter((c) => this.isOwn(c)));
  ownConnectionNames = computed(() => this.connections().filter((c) => this.isOwn(c)).map((c) => c.name));
  sortedConnections = computed(() => [...this.ownConnections(), ...this.shownConnections().filter((c) => !this.isOwn(c))]);

  ngOnInit(): void {
    this.linkedId.set(this.route.snapshot.queryParamMap.get('connection'));
    this.load();
  }

  load(): void {
    this.loading.set(true);
    this.loadError.set(null);
    this.api.list(this.gitHostConnectionOwner()).subscribe({
      next: (list) => {
        this.connections.set(list);
        this.loading.set(false);
        this.scrollToLinkedConnection();
        if (list.some((connection) => this.canChooseProjectForNewRepos(connection))) this.loadProjectSelectOptions();
      },
      error: (error: unknown) => {
        this.loadError.set(error);
        this.loading.set(false);
      },
    });
  }

  showConnection(id: string): void {
    this.linkedId.set(id);
    this.load();
  }

  isOwn(connection: GitHostConnectionSummary): boolean {
    return isSameGitHostConnectionOwner(connection.owner, this.gitHostConnectionOwner());
  }

  canManageRow(connection: GitHostConnectionSummary): boolean {
    return this.isOwn(connection) && (connection.can_manage ?? false) && this.writable();
  }

  getRowAccessState(connection: GitHostConnectionSummary): AccessState | null {
    if (!this.isOwn(connection) || !connection.can_manage || connection.git_host_type === 'github') return null;
    return { managed: connection.managed ?? false, canEdit: this.writable(), canTrigger: false };
  }

  canChooseProjectForNewRepos(connection: GitHostConnectionSummary): boolean {
    return connection.git_host_type === 'github' && this.canManageRow(connection);
  }

  getAutoAddProjectOptions(connection: GitHostConnectionSummary): SelectOption[] {
    const projects = this.projectSelectOptions() ?? [];
    const current = connection.auto_add_project;
    const options = current && !projects.some((option) => option['value'] === current) ? [...projects, { label: current, value: current }] : projects;
    return [{ label: 'Off', value: null }, ...options];
  }

  setAutoAddProject(connection: GitHostConnectionSummary, project: string | null): void {
    if ((connection.auto_add_project ?? null) === project || this.updatingConnectionId()) return;
    this.updatingConnectionId.set(connection.id);
    this.api.patch(this.gitHostConnectionOwner(), connection.id, { auto_add_project: project }).subscribe({
      next: () => {
        this.updatingConnectionId.set(null);
        this.connections.update((list) => list.map((c) => (c.id === connection.id ? { ...c, auto_add_project: project } : c)));
        this.notify.success(project ? `New flake repositories go to ${project}` : 'Stopped adding new repositories');
      },
      error: (error: unknown) => {
        this.updatingConnectionId.set(null);
        this.notify.failure("Couldn't change the project for new repositories", error);
        this.load();
      },
    });
  }

  approve(connection: GitHostConnectionSummary): void {
    if (this.updatingConnectionId()) return;
    this.updatingConnectionId.set(connection.id);
    this.api
      .create(this.gitHostConnectionOwner(), {
        name: connection.name,
        git_host_type: connection.git_host_type,
        installation_id: connection.github_installation_id,
      })
      .pipe(finalize(() => this.updatingConnectionId.set(null)))
      .subscribe({
        next: () => {
          this.notify.success('Approved the GitHub App installation');
          this.load();
        },
        error: (error: unknown) => this.notify.failure("Couldn't approve the GitHub App installation", error),
      });
  }

  get wildcardErrorMessage(): string | null {
    return wildcardError(this.autoAddTaskDefaultsFormValues.wildcard);
  }

  noTriggerErrorMessage(current: AutoAddedTaskDefaults | null | undefined): string | null {
    if (!current || buildDefaultsFromForm(current, this.autoAddTaskDefaultsFormValues).triggers.length > 0) return null;
    return 'Choose pushes, pull requests or both.';
  }

  toggleTaskSettings(connection: GitHostConnectionSummary): void {
    const defaults = connection.auto_add_task_defaults;
    if (this.openAutoAddTaskDefaultsConnectionId() === connection.id || !defaults) {
      this.openAutoAddTaskDefaultsConnectionId.set(null);
      return;
    }
    this.autoAddTaskDefaultsFormValues = {
      wildcard: defaults.wildcard.join(','),
      reportStatus: defaults.report_status,
      push: defaults.triggers.some((trigger) => trigger.type === 'reporter_push'),
      pullRequest: defaults.triggers.some((trigger) => trigger.type === 'reporter_pull_request'),
    };
    this.openAutoAddTaskDefaultsConnectionId.set(connection.id);
  }

  patchAddedTaskSettings(connection: GitHostConnectionSummary): void {
    const current = connection.auto_add_task_defaults;
    if (!current || this.wildcardErrorMessage || this.noTriggerErrorMessage(current) || this.updatingConnectionId()) return;
    const defaults = buildDefaultsFromForm(current, this.autoAddTaskDefaultsFormValues);
    this.updatingConnectionId.set(connection.id);
    this.api.patch(this.gitHostConnectionOwner(), connection.id, { auto_add_task_defaults: defaults }).subscribe({
      next: (response) => {
        this.updatingConnectionId.set(null);
        this.openAutoAddTaskDefaultsConnectionId.set(null);
        const saved = response.auto_add_task_defaults ?? defaults;
        this.connections.update((list) => list.map((c) => (c.id === connection.id ? { ...c, auto_add_task_defaults: saved } : c)));
        this.notify.success('Saved the settings for added tasks');
      },
      error: (error: unknown) => {
        this.updatingConnectionId.set(null);
        this.notify.failure("Couldn't save the settings for added tasks", error);
      },
    });
  }

  canReadDeliveries(connection: GitHostConnectionSummary): boolean {
    return connection.receives_events && (connection.can_manage || connection.owner.type === 'project');
  }

  isWaitingForSignIn(connection: GitHostConnectionSummary): boolean {
    return !!connection.oauth2_sign_in && !connection.access_token_refreshes_automatically;
  }

  canShowSignInButton(connection: GitHostConnectionSummary): boolean {
    return (
      !!connection.oauth2_sign_in &&
      connection.owner.type === 'project' &&
      this.isOwn(connection) &&
      this.access().canEdit &&
      isConnectionSameOriginAsOAuthApp(this.oauthApp, connection.base_url)
    );
  }

  signInToConnection(connection: GitHostConnectionSummary): void {
    const owner = this.gitHostConnectionOwner();
    if (owner.type !== 'project') return;
    window.location.href = buildOAuthSignInUrl(owner.name, connection.id);
  }

  tokenState(connection: GitHostConnectionSummary) {
    return accessTokenState(connection, this.clock.currentTimeMilliseconds());
  }

  openCreate(): void {
    this.dialog().openCreate();
  }

  openEdit(connection: GitHostConnectionSummary): void {
    this.dialog().openEdit(connection);
  }

  toggleDeliveries(connection: GitHostConnectionSummary): void {
    this.deliveriesShownFor.update((shown) => (shown === connection.id ? null : connection.id));
  }

  canCurrentUserListRepositoryGrants(connection: GitHostConnectionSummary): boolean {
    return (connection.can_manage ?? false) && connection.owner.type !== 'project';
  }

  toggleRepositoryGrantsVisibility(connection: GitHostConnectionSummary): void {
    this.expandedRepositoryGrantsConnectionId.update((shown) => (shown === connection.id ? null : connection.id));
  }

  toggleTasks(connection: GitHostConnectionSummary): void {
    if (this.tasksShownFor() === connection.id) {
      this.tasksShownFor.set(null);
      return;
    }
    this.tasksShownFor.set(connection.id);
    this.tasks.set(null);
    this.api.listTasks(this.gitHostConnectionOwner(), connection.id).subscribe({
      next: (tasks) => {
        if (this.tasksShownFor() === connection.id) this.tasks.set(tasks);
      },
      error: (error: unknown) => {
        this.tasksShownFor.set(null);
        this.notify.failure('Failed to load connection tasks', error);
      },
    });
  }

  test(connection: GitHostConnectionSummary): void {
    if (this.testingId()) return;
    this.testingId.set(connection.id);
    this.api.test(this.gitHostConnectionOwner(), connection.id).subscribe({
      next: (result) => {
        this.testingId.set(null);
        if (result.success) this.notify.success(`${connection.display_name}: Signed in as ${result.account ?? 'an unknown account'}`);
        else this.notify.failure(`${connection.display_name}: ${result.error ?? 'the Git host refused the access token.'}`, null);
      },
      error: (error: unknown) => {
        this.testingId.set(null);
        this.notify.failure(`Couldn't test ${connection.display_name}`, error);
      },
    });
  }

  webhookUrl(connection: GitHostConnectionSummary): string | null {
    return connection.receives_events && connection.git_host_type !== 'github' ? (connection.webhook_url ?? null) : null;
  }

  openMenu(event: Event, connection: GitHostConnectionSummary, menu: MenuComponent): void {
    const url = this.webhookUrl(connection);
    const items: MenuItem[] = url
      ? [{ label: 'Copy webhook URL', icon: 'content_copy', command: () => void this.notify.copyToClipboard(url, 'webhook URL') }]
      : [];
    if (this.canManageRow(connection)) {
      items.push({ label: 'Test', icon: 'play_arrow', command: () => this.test(connection) });
      if (!connection.managed) {
        items.push({ label: 'Delete', icon: 'delete', danger: true, command: () => this.remove(connection) });
      }
    }
    this.menuItems.set(items);
    menu.toggle(event);
  }

  remove(connection: GitHostConnectionSummary): void {
    this.confirm
      .confirm({
        title: 'Delete git host connection',
        target: formatEntityLabel(connection),
        consequence: 'Tasks that use this connection lose it and stop reporting commit status.',
        isIrreversible: true,
        confirmLabel: 'Delete',
        failure: "Couldn't delete git host connection",
        action: () => this.api.delete(this.gitHostConnectionOwner(), connection.id),
      })
      .subscribe(() => {
        this.connections.update((list) => list.filter((c) => c.id !== connection.id));
        this.notify.success('Git host connection deleted');
      });
  }

  private loadProjectSelectOptions(): void {
    if (this.projectSelectOptions()) return;
    this.projects.getAllProjects().subscribe({
      next: (projects) =>
        this.projectSelectOptions.set(
          projects
            .filter((project) => !project.managed && project.permissions.includes('createTask'))
            .map((project) => ({ label: project.display_name || project.name, value: project.name })),
        ),
      error: () => this.projectSelectOptions.set([]),
    });
  }

  private scrollToLinkedConnection(): void {
    const id = this.linkedId();
    if (!id) return;
    afterNextRender(() => document.getElementById(`connection-${id}`)?.scrollIntoView({ block: 'center' }), { injector: this.injector });
  }
}
