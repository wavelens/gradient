/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, computed, inject, signal } from '@angular/core';
import { RouterLink } from '@angular/router';
import { EMPTY, Observable, tap } from 'rxjs';
import { ButtonComponent, LoadStateComponent, MessageBannerComponent, TableComponent } from '@gradient/ui/ui';
import { AdminService } from '@core/services/admin.service';
import { BoardService } from '@core/services/board.service';
import { NotifyService } from '@core/services/notify.service';
import { PendingUserDecisionsService } from '@core/services/pending-invites.service';
import { ConfirmService } from '@shared/confirm';
import { links } from '@shared/routing';
import { runReloadIntervalWhileTabVisible } from '@shared/paging';
import { formatBytes, ServerTimestampToLocalDateTimePipe } from '@shared/text';
import { AdminStorageResponse, AdminTaskDto, AdminWorkerListEntry, BoardHealth, JobCountsResponse } from '@core/models';
import { confirmAndStartDeepGcForAllStorageBackends } from '../confirm-and-start-deep-gc';

const adminTaskListPollIntervalMs = 5_000;
const TASK_KIND_LABELS: Record<string, string> = { deep_gc: 'Deep GC' };
const DEEP_GC_PASS_LABELS: Record<string, string> = {
  blobs: 'Blobs',
  'exec-outputs': 'Exec output',
  logs: 'Logs',
  nars: 'NARs',
  partials: 'Partial uploads',
};

export function formatMaintenanceTaskKindLabel(kind: string): string {
  return TASK_KIND_LABELS[kind] ?? kind.replace(/_/g, ' ');
}

export function formatDeepGcCheckpointLabel(checkpoint: string): string {
  const [pass] = checkpoint.split('/');
  return DEEP_GC_PASS_LABELS[pass] ?? pass;
}

@Component({
  selector: 'app-admin-overview',
  standalone: true,
  imports: [RouterLink, ServerTimestampToLocalDateTimePipe, ButtonComponent, LoadStateComponent, MessageBannerComponent, TableComponent],
  template: `
      @if (failedTiles().length) {
        <gr-message-banner type="error">
          Couldn't load {{ failedTileNames() }}.
          <button grButton size="small" [text]="true" label="Retry" (click)="loadTiles()"></button>
        </gr-message-banner>
      }
      <div class="tiles">
        <a class="tile" [routerLink]="links.jobBoardPendingViewUrl()">
          <span class="label">Pending Jobs</span><span>{{ pendingJobsTotalCount() ?? '-' }}</span>
        </a>
        <a class="tile" [routerLink]="links.admin('workers')">
          <span class="label">Connected workers</span><span>{{ workers() ? connectedWorkerCount() + ' of ' + workers()?.length : '-' }}</span>
        </a>
        <a class="tile" [routerLink]="links.admin('workers')">
          <span class="label">Draining workers</span><span>{{ workers() ? drainingWorkerCount() : '-' }}</span>
        </a>
        <a class="tile" [routerLink]="links.admin('storage')">
          <span class="label">Free Disk Space</span>
          <span>{{ bytes(storage()?.disk_free_bytes) }}</span>
        </a>
        <div class="tile">
          <span class="label">Running Maintenance</span><span>{{ adminMaintenanceTaskPendingOrRunningCount() }}</span>
        </div>
        <a class="tile" [routerLink]="links.settings('invites')">
          <span class="label">Pending Requests</span><span>{{ pending.count() }}</span>
        </a>
      </div>

      <h2>Maintenance</h2>
      <gr-load-state [loading]="!health() && healthLoadError() === null" [error]="healthLoadError()" [empty]="!health()"
                     errorTitle="Failed to load the draining state" flat (retry)="loadHealth()">
      @if (health(); as h) {
      @if (h.draining) {
        <div class="drain-banner">Instance is draining. All servers pause scheduling and evaluations in progress wait. The state can persist across restarts until an admin disables it.</div>
      }
      <div class="actions">
        <button grButton severity="secondary" size="small" label="Run Deep GC" (click)="runDeepGc()"></button>
        @if (h.draining) {
          <button grButton severity="secondary" size="small" label="Disable Draining" [loading]="drainBusy()" (click)="disableDraining()"></button>
        } @else {
          <button grButton severity="danger" size="small" label="Enable Draining" (click)="enableDraining()"></button>
        }
      </div>
      }
      </gr-load-state>

      <gr-load-state [loading]="tasks() === null && taskListLoadError() === null" [empty]="tasks() === null" [error]="taskListLoadError()"
                     errorTitle="Failed to load admin tasks" flat (retry)="loadTasks()">
        <gr-table>
          <thead><tr><th>Task</th><th>Status</th><th>Step</th><th>Created</th><th>Finished</th><th>Error</th></tr></thead>
          <tbody>
            @for (t of tasks() ?? []; track t.id) {
              <tr>
                <td>{{ taskKindLabel(t.kind) }}</td>
                <td>{{ t.status }}</td>
                <td class="muted">{{ t.checkpoint && t.status !== 'completed' ? checkpointLabel(t.checkpoint) : '-' }}</td>
                <td>{{ t.created_at | serverDate }}</td>
                <td>{{ t.finished_at ? (t.finished_at | serverDate) : '-' }}</td>
                <td [class.bad]="!!t.error">{{ t.error ?? '' }}</td>
              </tr>
            } @empty {
              <tr><td colspan="6" class="muted">No admin tasks yet.</td></tr>
            }
          </tbody>
        </gr-table>
      </gr-load-state>
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: '../admin-area.scss',
})
export class AdminStatusTilesWithMaintenanceActionsComponent implements OnInit {
  private admin = inject(AdminService);
  private board = inject(BoardService);
  private confirm = inject(ConfirmService);
  private notify = inject(NotifyService);
  protected readonly pending = inject(PendingUserDecisionsService);

  protected readonly links = links;
  protected readonly bytes = formatBytes;
  protected readonly taskKindLabel = formatMaintenanceTaskKindLabel;
  protected readonly checkpointLabel = formatDeepGcCheckpointLabel;

  healthLoadError = signal<unknown>(null);
  failedTiles = signal<string[]>([]);
  health = signal<BoardHealth | null>(null);
  workers = signal<AdminWorkerListEntry[] | null>(null);
  storage = signal<AdminStorageResponse | null>(null);
  jobCounts = signal<JobCountsResponse | null>(null);
  tasks = signal<AdminTaskDto[] | null>(null);
  taskListLoadError = signal<unknown>(null);
  drainBusy = signal(false);

  readonly connectedWorkerCount = computed(() => (this.workers() ?? []).filter((w) => w.connected).length);
  readonly drainingWorkerCount = computed(() => (this.workers() ?? []).filter((w) => w.live?.draining).length);
  readonly pendingJobsTotalCount = computed(() => {
    const counts = this.jobCounts();
    return counts ? counts.pending + counts.other_pending : null;
  });
  protected readonly failedTileNames = computed(() => new Intl.ListFormat('en', { type: 'conjunction' }).format(this.failedTiles()));
  readonly adminMaintenanceTaskPendingOrRunningCount = computed(
    () => (this.tasks() ?? []).filter((t) => t.status === 'pending' || t.status === 'running').length,
  );

  constructor() {
    runReloadIntervalWhileTabVisible(
      () => (this.adminMaintenanceTaskPendingOrRunningCount() > 0 ? this.requestAdminMaintenanceTasks() : EMPTY),
      adminTaskListPollIntervalMs,
    );
  }

  ngOnInit(): void {
    this.load();
  }

  private load(): void {
    this.loadHealth();
    this.loadTiles();
    this.loadTasks();
  }

  loadHealth(): void {
    this.healthLoadError.set(null);
    this.board.getHealth().subscribe({
      next: (health) => this.health.set(health),
      error: (error: unknown) => this.healthLoadError.set(error),
    });
  }

  loadTiles(): void {
    this.failedTiles.set([]);
    this.loadTile('pending jobs', this.board.getJobCounts().pipe(tap((counts) => this.jobCounts.set(counts))));
    this.loadTile('workers', this.admin.listWorkers().pipe(tap((workers) => this.workers.set(workers))));
    this.loadTile('disk space', this.admin.getDiskAndStorageUsageByCacheProjectAndTask().pipe(tap((storage) => this.storage.set(storage))));
    this.loadTile('pending requests', this.pending.fetchAndStorePendingDecisions());
  }

  private loadTile(name: string, request: Observable<unknown>): void {
    request.subscribe({ error: () => this.failedTiles.update((names) => [...names, name]) });
  }

  private requestAdminMaintenanceTasks(): Observable<AdminTaskDto[]> {
    return this.admin.listTasks().pipe(tap((t) => this.tasks.set(t)));
  }

  loadTasks(): void {
    this.taskListLoadError.set(null);
    this.requestAdminMaintenanceTasks().subscribe({ error: (error: unknown) => this.taskListLoadError.set(error) });
  }

  private reloadInstanceHealthAndAdminMaintenanceTasks(): void {
    this.loadHealth();
    this.loadTasks();
  }

  runDeepGc(): void {
    confirmAndStartDeepGcForAllStorageBackends(this.confirm, this.admin).subscribe(() => {
      this.notify.success('Deep GC started');
      this.reloadInstanceHealthAndAdminMaintenanceTasks();
    });
  }

  enableDraining(): void {
    this.confirm.confirm({
      title: 'Enable Draining',
      target: 'All projects on this instance',
      consequence: "No server can start a new evaluation or build. Evaluations in progress wait. Server restarts don't turn draining off. An admin can disable it.",
      confirmLabel: 'Enable Draining',
      failure: 'Failed to enable draining.',
      severity: 'danger',
      action: () => this.admin.setDraining(true),
    }).subscribe(() => {
      this.notify.success('Draining enabled');
      this.reloadInstanceHealthAndAdminMaintenanceTasks();
    });
  }

  disableDraining(): void {
    this.drainBusy.set(true);
    this.admin.setDraining(false).subscribe({
      next: () => { this.drainBusy.set(false); this.reloadInstanceHealthAndAdminMaintenanceTasks(); },
      error: (error: unknown) => {
        this.drainBusy.set(false);
        this.notify.failure('Failed to disable draining', error);
      },
    });
  }
}
