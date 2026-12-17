/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import type { ExecJobResponse } from '@core/models';
import { ExecJobInfoComponent } from './exec-job-info.component';

const JOB = {
  status: 'queued',
  architecture: 'x86_64-linux',
  guest: { cpus: 4, memory_mb: 2048, disk_mb: 0 },
  nodes: 1,
  labels: ['3d-printer'],
  devices: [{ name: 'nvidia', count: 2 }],
  mounts: [],
  secrets: ['lab-key'],
  network: true,
  ssh: true,
  ports: [6006, 8080],
  image: null,
  timeout_secs: 5400,
  max_silent_secs: null,
  retries: 1,
  attempts: [{ number: 1 }],
  waiting_reason: {
    kind: 'exec_workers',
    unmet: { labels: [], devices: [], mounts: [], nodes: 0, custom_image: false, ssh: true, ports: [6006] },
    connected_workers: 2,
    matching_workers: 0,
  },
} as unknown as ExecJobResponse;

function render(job: ExecJobResponse, attemptNumber: number | null = null): HTMLElement {
  TestBed.configureTestingModule({ imports: [ExecJobInfoComponent] });
  const fixture = TestBed.createComponent(ExecJobInfoComponent);
  fixture.componentRef.setInput('job', job);
  fixture.componentRef.setInput('attemptNumber', attemptNumber);
  fixture.detectChanges();
  return fixture.nativeElement as HTMLElement;
}

function rows(root: HTMLElement): Record<string, string> {
  return Object.fromEntries(Array.from(root.querySelectorAll('[data-testid="exec-job-requested-resources-table"] tr')).map((row) => [
    row.querySelector('td.label')?.textContent?.trim() ?? '',
    Array.from(row.querySelectorAll('.values > span')).map((value) => value.textContent?.trim()).join(', '),
  ]));
}

describe('ExecJobInfoComponent', () => {
  it('lists the requested fields and leaves out unset ones', () => {
    expect(rows(render(JOB))).toEqual({
      Architecture: 'x86_64-linux',
      Guest: '4 CPUs · 2048 MB memory',
      Nodes: '1',
      Labels: '3d-printer',
      Devices: 'nvidia:2',
      Secrets: 'lab-key',
      Network: 'Yes',
      SSH: 'Yes',
      Ports: '6006, 8080',
      Timeout: '1h 30m',
      Attempt: '1 of 2',
    });
  });

  it('drops the retry budget once manual reruns go past it', () => {
    const rerun = { ...JOB, retries: 0, attempts: [{ number: 1 }, { number: 2 }] } as unknown as ExecJobResponse;
    expect(rows(render(rerun))['Attempt']).toBe('2');
  });

  it('Exclude attempts that lost their worker from the retry budget.', () => {
    const restartedAfterWorkerLoss = {
      ...JOB,
      retries: 2,
      attempts: [{ number: 1, end_reason: 'lost' }, { number: 2 }],
    } as unknown as ExecJobResponse;
    expect(rows(render(restartedAfterWorkerLoss))['Attempt']).toBe('2 of 4');
  });

  it('names the attempt selected on the page, not the newest one', () => {
    const retried = { ...JOB, retries: 2, attempts: [{ number: 1 }, { number: 2 }] } as unknown as ExecJobResponse;
    expect(rows(render(retried, 1))['Attempt']).toBe('1 of 3');
  });

  it('leaves the wait reason to the banner above every view', () => {
    expect(render(JOB).textContent).not.toContain('needs a worker');
  });
});
