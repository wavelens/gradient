/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { WorkerListEntry } from '@core/models';
import { WorkerNameCellComponent } from './worker-name-cell.component';

function text(worker: WorkerListEntry): string {
  const fixture = TestBed.createComponent(WorkerNameCellComponent);
  fixture.componentRef.setInput('worker', worker);
  fixture.detectChanges();
  return (fixture.nativeElement as HTMLElement).textContent!.replace(/\s+/g, ' ').trim();
}

describe('WorkerNameCellComponent', () => {
  it('names the proxy of an added worker and falls back to the ID', () => {
    expect(text({ worker_id: 'a1', display_name: 'VM 1', via: { worker_id: 'p1', display_name: 'Proxy' } })).toMatch(/^VM 1 ?via Proxy$/);
    expect(text({ worker_id: 'w1', display_name: null })).toBe('w1');
  });
});
