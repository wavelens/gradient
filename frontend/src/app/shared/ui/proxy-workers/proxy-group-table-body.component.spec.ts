/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { ProxyWorkerGroup, WorkerListEntry } from '@core/models';
import { ProxyGroupTableBodyComponent } from './proxy-group-table-body.component';

const via = { worker_id: 'p', display_name: 'Builder' };

@Component({
  standalone: true,
  imports: [ProxyGroupTableBodyComponent],
  template: `
    <table><tbody app-proxy-group-table-body [group]="group()" [cells]="cells"></tbody></table>
    <ng-template #cells let-worker let-added="added"><td>{{ worker.worker_id }} {{ added.length }}</td></ng-template>
  `,
})
class HostComponent {
  group = signal<ProxyWorkerGroup<WorkerListEntry>>({ worker: { worker_id: 'p' }, added: [{ worker_id: 'a', via }] });
}

describe('ProxyGroupTableBodyComponent', () => {
  it('draws the cells for the proxy and, while the list is open, for each added worker', () => {
    const fixture = TestBed.createComponent(HostComponent);
    fixture.detectChanges();
    const body = (fixture.nativeElement as HTMLElement).querySelector('tbody')!;
    const cells = () => Array.from(body.querySelectorAll('td')).map((td) => td.textContent);
    expect(cells()).toEqual(['p 1', 'a 0']);
    expect(Array.from(body.querySelectorAll('th')).map((th) => th.getAttribute('scope'))).toEqual(['rowgroup', 'row']);

    body.querySelector('button')!.click();
    fixture.detectChanges();
    expect(cells()).toEqual(['p 1']);
  });
});
