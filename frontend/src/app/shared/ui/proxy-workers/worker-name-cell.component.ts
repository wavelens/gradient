/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, input } from '@angular/core';
import { WorkerListEntry } from '@core/models';

@Component({
  selector: 'app-worker-name-cell',
  standalone: true,
  template: `
    <span>{{ worker().display_name ?? worker().worker_id }}</span>
    @if (worker().via; as proxy) {
      <span class="via">via {{ proxy.display_name }}</span>
    }
    <ng-content />
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './worker-name-cell.component.scss',
  host: { '[class.is-nested]': 'nested()' },
})
export class WorkerNameCellComponent {
  worker = input.required<WorkerListEntry>();
  nested = input(false, { transform: booleanAttribute });
}
