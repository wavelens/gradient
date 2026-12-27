/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { describe, expect, it } from 'vitest';
import { countAddedWorkerStatesAndJobs, groupWorkersByProxy, runningJobsText, WorkerListEntry } from './worker.model';

const live = { draining: false, assigned_job_count: 1, max_concurrent_builds: 4 };

function added(worker_id: string, proxy: string, overrides: Partial<WorkerListEntry> = {}): WorkerListEntry {
  return { worker_id, display_name: worker_id, connected: true, live, via: { worker_id: proxy, display_name: proxy }, ...overrides };
}

function shape(workers: WorkerListEntry[]) {
  return groupWorkersByProxy(workers).map((group) => [group.worker.worker_id, group.added.map((w) => w.worker_id)]);
}

describe('groupWorkersByProxy', () => {
  it('puts added workers below their proxy, in any order of the list', () => {
    expect(shape([added('a1', 'p1'), { worker_id: 'own' }, { worker_id: 'p1' }, added('b1', 'p2'), { worker_id: 'p2' }])).toEqual([
      ['own', []],
      ['p1', ['a1']],
      ['p2', ['b1']],
    ]);
  });

  it('keeps a worker whose proxy is not in the list as an entry of its own', () => {
    expect(shape([added('a1', 'gone'), { worker_id: 'own' }])).toEqual([['a1', []], ['own', []]]);
  });

  it('never loses a worker whose proxy was itself added by a proxy', () => {
    expect(shape([{ worker_id: 'p1' }, added('a1', 'p1'), added('a2', 'a1')])).toEqual([['p1', ['a1']], ['a2', []]]);
  });

  it('lists offline workers first, then full disks, then drains, then the rest', () => {
    const workers = [
      { worker_id: 'p1' },
      added('a', 'p1'),
      added('b', 'p1', { live: { ...live, draining: true } }),
      added('c', 'p1', { requested_by_admin: true }),
      added('d', 'p1', { live: { ...live, disk_almost_full: true, draining: true } }),
      added('e', 'p1', { connected: false, live: null }),
    ];
    expect(shape(workers)).toEqual([['p1', ['e', 'd', 'b', 'c', 'a']]]);
  });

  it('orders names by their numbers within a state', () => {
    const workers = [{ worker_id: 'p1' }, added('vm-10', 'p1'), added('vm-2', 'p1'), added('vm-30', 'p1', { connected: false, live: null })];
    expect(shape(workers)).toEqual([['p1', ['vm-30', 'vm-2', 'vm-10']]]);
  });
});

describe('countAddedWorkerStatesAndJobs', () => {
  it('counts drains with and without an admin and jobs only of connected workers', () => {
    const workers = [
      added('a', 'p'),
      added('b', 'p', { requested_by_admin: true }),
      added('c', 'p', { live: { ...live, draining: true, disk_almost_full: true } }),
      added('d', 'p', { connected: false, live: null }),
    ];
    expect(countAddedWorkerStatesAndJobs(workers)).toEqual({
      total: 4, offline: 1, draining: 2, diskFull: 1, runningJobs: 3, maximumJobs: 12,
    });
  });
});

describe('runningJobsText', () => {
  it('shows the sum of the added workers for a proxy, which runs no jobs itself', () => {
    const proxy = { worker_id: 'p', live: { ...live, assigned_job_count: 0, max_concurrent_builds: 99 } };
    expect(runningJobsText(proxy, [added('a', 'p'), added('b', 'p')])).toBe('2 / 8');
    expect(runningJobsText(proxy)).toBe('0 / 99');
    expect(runningJobsText({ worker_id: 'w', live: null })).toBeNull();
  });

  it('shows no job numbers for a proxy when neither it nor its workers are live', () => {
    const offline = { worker_id: 'p', connected: false, live: null };
    expect(runningJobsText(offline, [added('a', 'p', { connected: false, live: null })])).toBeNull();
    expect(runningJobsText(offline, [added('a', 'p')])).toBe('1 / 4');
  });
});
