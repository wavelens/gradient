/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, input, output } from '@angular/core';
import { Observable } from 'rxjs';
import { WorkerListEntry } from '@core/models';
import { BadgeComponent, ButtonComponent, TooltipDirective } from '@gradient/ui/ui';
import { ConfirmService } from '@shared/confirm';

const drainingBadgeWorkerDrainedItselfTooltip =
  'The worker started this drain on its own, for example during shutdown. Worker restarts remove the drain.';

export function confirmAndDrainWorker<T>(confirm: ConfirmService, worker: string, drain: () => Observable<T>): Observable<T> {
  return confirm.confirm({
    title: 'Worker Drain',
    target: worker,
    consequence: 'The worker can finish running jobs. New jobs wait for Undrain.',
    confirmLabel: 'Drain',
    failure: 'Failed to drain workers',
    action: drain,
  });
}

@Component({
  selector: 'app-worker-drain-badge',
  standalone: true,
  imports: [BadgeComponent, TooltipDirective],
  template: `
    @if (requestedByAdmin()) {
      <gr-badge severity="warning">Draining</gr-badge>
    } @else if (draining()) {
      <gr-badge severity="warning" tabindex="0" [grTooltip]="drainStartTooltip()">Draining</gr-badge>
    }
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class WorkerDrainingBadgeComponent {
  draining = input(false);
  requestedByAdmin = input(false);
  proxyName = input<string | null>();

  protected readonly drainStartTooltip = computed(() => {
    const proxyName = this.proxyName();
    return proxyName
      ? `The proxy "${proxyName}" or the worker itself started this drain. End the drain there.`
      : drainingBadgeWorkerDrainedItselfTooltip;
  });
}

@Component({
  selector: 'app-worker-drain-button',
  standalone: true,
  imports: [ButtonComponent],
  template: `
    @let w = worker();
    @if (w.requested_by_admin || (w.live && !w.live.draining)) {
      <button grButton severity="secondary" size="small" [label]="label()" [attr.aria-label]="label() + ' ' + (w.display_name ?? w.worker_id)"
        [icon]="w.requested_by_admin ? 'play_arrow' : 'pause'" [loading]="loading()" [disabled]="disabled()"
        (click)="w.requested_by_admin ? undrain.emit() : drain.emit()"></button>
    }
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class WorkerDrainButtonComponent {
  worker = input.required<WorkerListEntry>();
  loading = input(false);
  disabled = input(false);
  drain = output<void>();
  undrain = output<void>();

  protected readonly label = computed(() => (this.worker().requested_by_admin ? 'Undrain' : 'Drain'));
}
