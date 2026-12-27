/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, input, output } from '@angular/core';
import { WorkerCardComponent, WorkerCardGridComponent, WorkerCardWorkerInput } from '../worker-card/worker-card.component';
import { WorkerDrainButtonComponent } from '../worker-drain/worker-drain';
import { ProxyWorkersToggleComponent } from './proxy-workers-toggle.component';

@Component({
  selector: 'app-proxy-workers',
  standalone: true,
  imports: [ProxyWorkersToggleComponent, WorkerCardComponent, WorkerCardGridComponent, WorkerDrainButtonComponent],
  template: `
    <app-proxy-workers-toggle #toggle [workers]="workers()" showWithoutWorkers />
    @if (toggle.open() && workers().length > 0) {
      <app-worker-card-list nested [attr.aria-label]="'Workers of ' + proxyName()">
        @for (worker of workers(); track worker.worker_id) {
          <app-worker-card nested [worker]="worker" [showWorkerLastConnectionErrorReason]="showWorkerLastConnectionErrorReason()">
            @if (canDrain()) {
              <app-worker-drain-button slot="actions" [worker]="worker" [loading]="busyWorkerId() === worker.worker_id"
                (drain)="drain.emit(worker)" (undrain)="undrain.emit(worker)" />
            }
          </app-worker-card>
        }
      </app-worker-card-list>
    }
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './proxy-workers.component.scss',
})
export class ProxyWorkersComponent<T extends WorkerCardWorkerInput> {
  proxyName = input.required<string>();
  workers = input.required<T[]>();
  canDrain = input(false);
  busyWorkerId = input<string | null>(null);
  showWorkerLastConnectionErrorReason = input(false, { transform: booleanAttribute });
  drain = output<T>();
  undrain = output<T>();
}
