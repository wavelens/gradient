/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, input } from '@angular/core';
import { runningJobsText, type ProjectWorkerEntry, type TeamWorkerEntry, type WorkerListEntry } from '@core/models';
import { BadgeComponent, IconComponent, PopoverComponent } from '@gradient/ui/ui';
import { AllowedCapabilitiesComponent } from '../allowed-capabilities/allowed-capabilities.component';
import { WorkerDrainingBadgeComponent } from '../worker-drain/worker-drain';

type SharedWorkerEntryPropertyNames = keyof ProjectWorkerEntry & keyof TeamWorkerEntry;

export type WorkerCardWorkerInput = Pick<ProjectWorkerEntry, SharedWorkerEntryPropertyNames>;

@Component({
  selector: 'app-worker-card-list',
  standalone: true,
  template: '<ng-content></ng-content>',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './worker-card-list.component.scss',
  host: { role: 'list', '[class.is-nested]': 'nested()' },
})
export class WorkerCardGridComponent {
  nested = input(false, { transform: booleanAttribute });
}

@Component({
  selector: 'app-worker-card',
  standalone: true,
  imports: [AllowedCapabilitiesComponent, BadgeComponent, IconComponent, PopoverComponent, WorkerDrainingBadgeComponent],
  templateUrl: './worker-card.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './worker-card.component.scss',
  host: {
    role: 'listitem',
    '[class.is-offline]': '!worker().connected',
    '[class.has-error]': '!!connectionFailureReason()',
    '[class.is-nested]': 'nested()',
  },
})
export class WorkerCardComponent {
  worker = input.required<WorkerCardWorkerInput>();
  addedWorkers = input<WorkerListEntry[]>([]);
  nested = input(false, { transform: booleanAttribute });
  showWorkerLastConnectionErrorReason = input(false, { transform: booleanAttribute });

  protected readonly activeWorkerJobsText = computed(() =>
    this.worker().active ? runningJobsText(this.worker(), this.addedWorkers()) : null);

  protected readonly jobCountStatusText = computed(() => {
    const worker = this.worker();
    if (this.activeWorkerJobsText()) return 'Running jobs';
    if (!worker.active) return '';
    return worker.connected ? 'No jobs for this project' : '';
  });

  protected readonly connectionFailureReason = computed(() => {
    const worker = this.worker();
    const shown = worker.active && !worker.connected && this.showWorkerLastConnectionErrorReason();
    return shown ? worker.last_error?.reason ?? null : null;
  });

  protected readonly jobCountStatusTitle = computed(() => {
    const worker = this.worker();
    if (worker.active && worker.connected && !this.activeWorkerJobsText()) {
      return 'Reconnect the worker with the project token to run jobs for this project.';
    }
    return this.jobCountStatusText();
  });
}
