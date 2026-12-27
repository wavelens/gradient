/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, computed, inject, input, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { TeamsService } from '@core/services/teams.service';
import { AuthService } from '@core/services/auth.service';
import { ConfigService } from '@core/services/config.service';
import { apiErrorMessage } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import {
  ALL_ALLOWED,
  AllowedCapabilities,
  changedCapabilities,
  changedSettings,
  getMaxValueError,
  getWorkersAddedByProxy,
  gradientCiHost,
  groupWorkersByProxy,
  NEW_REGISTRATION_DEFAULTS,
  ProxyWorkerGroup,
  TeamResponse,
  TeamWorkerEntry,
  WorkerConnection,
  PatchWorkerRequest,
  WorkerRegistrationSettings,
} from '@core/models';
import {
  AllowedCapabilitiesComponent,
  confirmAndDrainWorker,
  confirmDisableAddWorkersAndSave,
  GradientCiConnectComponent,
  ProxyWorkersComponent,
  WorkerCardComponent,
  WorkerAddPermissionFieldsComponent,
  WorkerCardGridComponent,
  WorkerDrainButtonComponent,
} from '@shared/ui';
import { ConfirmService } from '@shared/confirm';
import { ServerConfigurationManagedLockButtonComponent, canManageTeam } from '@shared/access';
import { RegisterWorkerDialogComponent } from '@shared/worker-registration-dialog/register-worker-dialog.component';
import { EMPTY, Observable, map, tap } from 'rxjs';
import { runReloadIntervalWhileTabVisible } from '@shared/paging';
import {
  ButtonComponent,
  DialogComponent,
  FormFieldComponent,
  InputDirective,
  LoadStateComponent,
  MenuButtonComponent,
  MenuItem,
  SettingsSectionComponent,
} from '@gradient/ui/ui';

const groupHasConnectedWorker = ({ worker, added }: ProxyWorkerGroup<TeamWorkerEntry>) =>
  worker.connected || added.some((w) => w.connected);

@Component({
  selector: 'app-team-workers',
  standalone: true,
  imports: [
    AllowedCapabilitiesComponent,
    FormsModule,
    GradientCiConnectComponent,
    RegisterWorkerDialogComponent,
    ButtonComponent,
    DialogComponent,
    FormFieldComponent,
    InputDirective,
    LoadStateComponent,
    MenuButtonComponent,
    ServerConfigurationManagedLockButtonComponent,
    SettingsSectionComponent,
    WorkerCardComponent,
    WorkerCardGridComponent,
    WorkerDrainButtonComponent,
    ProxyWorkersComponent,
    WorkerAddPermissionFieldsComponent,
  ],
  templateUrl: './team-workers.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class TeamWorkersComponent implements OnInit {
  private teams = inject(TeamsService);
  private authService = inject(AuthService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  config = inject(ConfigService);

  team = input.required<TeamResponse>();
  workers = signal<TeamWorkerEntry[]>([]);
  showOffline = signal(false);
  loading = signal(true);
  loadError = signal<unknown>(null);
  busy = signal<string | null>(null);
  editError = signal<string | null>(null);
  showRegister = signal(false);
  showGradientCiConnect = signal(false);
  editing = signal<TeamWorkerEntry | null>(null);
  editName = '';
  editAllowed: AllowedCapabilities = ALL_ALLOWED;
  editSettings: WorkerRegistrationSettings = NEW_REGISTRATION_DEFAULTS;

  isAdmin = computed(() => canManageTeam(this.team(), this.authService.user()));
  private groups = computed(() => groupWorkersByProxy(this.workers()));
  offlineCount = computed(() =>
    this.groups().filter((group) => !groupHasConnectedWorker(group)).reduce((count, { added }) => count + 1 + added.length, 0));
  shownGroups = computed(() => (this.showOffline() ? this.groups() : this.groups().filter(groupHasConnectedWorker)));
  canConnectGradientCi = computed(
    () => this.isAdmin() && this.config.gradientCiEnabled && !this.workers().some((w) => w.gradient_ci),
  );
  workerMenus = computed(() => new Map(this.workers().filter((w) => !w.via).map((w) => [w.worker_id, this.menuFor(w)])));

  private menuFor(worker: TeamWorkerEntry): MenuItem[] {
    if (!this.isAdmin()) return [];
    const isWorkerRequestRunning = this.busy() === worker.worker_id;
    const workerDrainMenuItem: MenuItem[] = worker.requested_by_admin
      ? [{ label: 'Undrain', icon: 'play_arrow', disabled: isWorkerRequestRunning, command: () => this.cancelAdminRequestedWorkerDrain(worker) }]
      : worker.live && !worker.live.draining
        ? [{ label: 'Drain', icon: 'hourglass_bottom', disabled: isWorkerRequestRunning, command: () => this.confirmAndStartWorkerDrain(worker) }]
        : [];
    return [
      worker.managed
        ? { label: 'View', icon: 'visibility', command: () => this.openEdit(worker) }
        : { label: 'Edit', icon: 'edit', disabled: isWorkerRequestRunning, command: () => this.openEdit(worker) },
      ...workerDrainMenuItem,
      worker.active
        ? { label: 'Deactivate', icon: 'pause', disabled: isWorkerRequestRunning, command: () => this.confirmDeactivateTeamWorkerAndReloadList(worker) }
        : { label: 'Activate', icon: 'play_arrow', disabled: isWorkerRequestRunning, command: () => this.reactivateWorker(worker) },
      ...(worker.managed
        ? []
        : [{ separator: true }, { label: 'Delete', icon: 'delete', danger: true, disabled: isWorkerRequestRunning, command: () => this.remove(worker) }]),
    ];
  }

  statusOf = (workerId: string): Observable<WorkerConnection | undefined> =>
    this.teams.workers(this.teamName).pipe(map((workers) => workers.find((w) => w.worker_id === workerId)));

  get teamName(): string {
    return this.team().name;
  }

  get gradientCiHost(): string {
    return gradientCiHost(this.config.gradientCiUrl);
  }

  get gradientCiLabel(): string {
    return `${window.location.host} / ${this.teamName}`;
  }

  constructor() {
    runReloadIntervalWhileTabVisible(() => this.loading() || this.loadError() !== null ? EMPTY :
      this.teams.workers(this.teamName).pipe(tap((workers) => this.workers.set(workers))));
  }

  ngOnInit(): void {
    this.load();
  }

  load(): void {
    this.loading.set(true);
    this.loadError.set(null);
    this.refreshWorkers();
  }

  private refreshWorkers(): void {
    this.teams.workers(this.teamName).subscribe({
      next: (workers) => {
        this.workers.set(workers);
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.loadError.set(error);
        this.loading.set(false);
      },
    });
  }

  editNameError(): string | null {
    return this.editing()?.gradient_ci || this.editName.trim() ? null : 'Enter a display name.';
  }

  reactivateWorker(worker: TeamWorkerEntry): void {
    this.busy.set(worker.worker_id);
    this.teams.updateWorker(this.teamName, worker.worker_id, { active: true }).subscribe({
      next: () => {
        this.busy.set(null);
        this.notify.success('Worker activated');
        this.load();
      },
      error: (err: unknown) => {
        this.busy.set(null);
        this.notify.failure('Failed to activate worker', err);
      },
    });
  }

  confirmDeactivateTeamWorkerAndReloadList(worker: TeamWorkerEntry): void {
    this.confirm
      .confirm({
        title: 'Disable Worker',
        target: worker.display_name,
        consequence: 'Workers stop at once and abort running jobs. Drain first to let jobs finish.',
        confirmLabel: 'Deactivate',
        failure: 'Failed to deactivate worker',
        severity: 'danger',
        action: () => this.teams.updateWorker(this.teamName, worker.worker_id, { active: false }),
      })
      .subscribe(() => {
        this.notify.success('Worker deactivated');
        this.load();
      });
  }

  confirmAndStartWorkerDrain(worker: TeamWorkerEntry): void {
    confirmAndDrainWorker(this.confirm, worker.display_name, () =>
      this.teams.updateWorker(this.teamName, worker.worker_id, { draining: true }),
    ).subscribe(() => {
      this.notify.success('Drain started');
      this.refreshWorkers();
    });
  }

  cancelAdminRequestedWorkerDrain(worker: TeamWorkerEntry): void {
    this.busy.set(worker.worker_id);
    this.teams.updateWorker(this.teamName, worker.worker_id, { draining: false }).subscribe({
      next: () => {
        this.busy.set(null);
        this.notify.success('Drain stopped');
        this.refreshWorkers();
      },
      error: (err: unknown) => {
        this.busy.set(null);
        this.notify.failure('Failed to stop drain', err);
      },
    });
  }

  openEdit(worker: TeamWorkerEntry): void {
    this.editName = worker.display_name;
    this.editAllowed = worker;
    this.editSettings = worker;
    this.editError.set(null);
    this.editing.set(worker);
  }

  saveEdit(): void {
    const worker = this.editing();
    if (!worker || this.busy() === 'edit' || this.editNameError() || getMaxValueError(this.editSettings)) return;
    const patch: PatchWorkerRequest = {
      ...changedCapabilities(worker, this.editAllowed),
      ...changedSettings(worker, this.editSettings),
    };
    if (this.editName.trim() !== worker.display_name) patch.display_name = this.editName.trim();
    if (Object.keys(patch).length === 0) {
      this.editing.set(null);
      return;
    }
    const save = () => this.teams.updateWorker(this.teamName, worker.worker_id, patch);
    const added = getWorkersAddedByProxy(this.workers(), worker.worker_id);
    this.editError.set(null);
    if (patch.can_manage_workers === false && added.length > 0) {
      confirmDisableAddWorkersAndSave(this.confirm, worker.display_name, added.length, save).subscribe(() => this.afterWorkerSaved());
      return;
    }
    this.busy.set('edit');
    save().subscribe({
      next: () => {
        this.busy.set(null);
        this.afterWorkerSaved();
      },
      error: (err: unknown) => {
        this.busy.set(null);
        this.editError.set(apiErrorMessage(err, 'Failed to change the worker.'));
      },
    });
  }

  private afterWorkerSaved(): void {
    this.editing.set(null);
    this.notify.success('Worker saved');
    this.load();
  }

  remove(worker: TeamWorkerEntry): void {
    this.confirm
      .confirm({
        title: 'Delete worker',
        target: worker.display_name,
        consequence: `${worker.display_name} is deleted and stops running builds for this team.`,
        confirmLabel: 'Delete',
        failure: 'Failed to delete the worker.',
        action: () => this.teams.removeWorker(this.teamName, worker.worker_id),
      })
      .subscribe(() => {
        this.notify.success('Worker deleted');
        this.load();
      });
  }
}
