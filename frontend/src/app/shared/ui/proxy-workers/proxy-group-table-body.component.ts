/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { NgTemplateOutlet } from '@angular/common';
import { ChangeDetectionStrategy, Component, TemplateRef, booleanAttribute, input } from '@angular/core';
import { ProxyWorkerGroup, WorkerListEntry } from '@core/models';
import { ProxyWorkersToggleComponent } from './proxy-workers-toggle.component';
import { WorkerNameCellComponent } from './worker-name-cell.component';

@Component({
  selector: 'tbody[app-proxy-group-table-body]',
  standalone: true,
  imports: [NgTemplateOutlet, ProxyWorkersToggleComponent, WorkerNameCellComponent],
  template: `
    <tr>
      <th [class.mono]="monospaceNames()" [attr.scope]="group().added.length > 0 ? 'rowgroup' : 'row'">
        <app-worker-name-cell [worker]="group().worker">
          <app-proxy-workers-toggle #toggle [workers]="group().added" [showWithoutWorkers]="showWithoutWorkers()" />
        </app-worker-name-cell>
      </th>
      <ng-container *ngTemplateOutlet="cells(); context: { $implicit: group().worker, added: group().added }" />
    </tr>
    @if (toggle.open()) {
      @for (worker of group().added; track worker.worker_id) {
        <tr>
          <th [class.mono]="monospaceNames()" scope="row"><app-worker-name-cell nested [worker]="worker" /></th>
          <ng-container *ngTemplateOutlet="cells(); context: { $implicit: worker, added: [] }" />
        </tr>
      }
    }
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ProxyGroupTableBodyComponent<T extends WorkerListEntry> {
  group = input.required<ProxyWorkerGroup<T>>();
  cells = input.required<TemplateRef<unknown>>();
  showWithoutWorkers = input(false, { transform: booleanAttribute });
  monospaceNames = input(false, { transform: booleanAttribute });
}
