/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, input, signal } from '@angular/core';
import { WorkerListEntry, countAddedWorkerStatesAndJobs } from '@core/models';
import { BadgeComponent, IconComponent } from '@gradient/ui/ui';
import { plural } from '@shared/text';

const INITIAL_OPEN_WORKER_LIMIT = 5;

@Component({
  selector: 'app-proxy-workers-toggle',
  standalone: true,
  imports: [BadgeComponent, IconComponent],
  template: `
    @let shown = counts();
    @if (shown.total > 0) {
      <button type="button" class="toggle" [attr.aria-expanded]="open()" (click)="toggle()"
        [attr.aria-label]="'proxy · ' + plural(shown.total, 'worker') + ' of ' + workers()[0].via?.display_name">
        <gr-icon [name]="open() ? 'expand_more' : 'chevron_right'" size="sm" />
        proxy · {{ plural(shown.total, 'worker') }}
      </button>
      @if (shown.offline > 0) { <gr-badge severity="danger">{{ shown.offline }} offline</gr-badge> }
      @if (shown.diskFull > 0) { <gr-badge severity="danger">{{ shown.diskFull }} disk full</gr-badge> }
      @if (shown.draining > 0) { <gr-badge severity="warning">{{ shown.draining }} draining</gr-badge> }
    } @else if (showWithoutWorkers()) {
      <span class="without-workers">proxy · {{ plural(0, 'worker') }}</span>
    }
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './proxy-workers-toggle.component.scss',
})
export class ProxyWorkersToggleComponent {
  workers = input.required<WorkerListEntry[]>();
  showWithoutWorkers = input(false, { transform: booleanAttribute });
  private readonly workerListOpenChoice = signal<boolean | null>(null);
  readonly open = computed(() => this.workerListOpenChoice() ?? this.workers().length <= INITIAL_OPEN_WORKER_LIMIT);

  protected readonly plural = plural;
  protected readonly counts = computed(() => countAddedWorkerStatesAndJobs(this.workers()));

  protected toggle(): void {
    this.workerListOpenChoice.set(!this.open());
  }
}
