/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { ProjectWorkerEntry, ProxyWorker } from './api.generated';

export type AllowedCapabilities = Pick<
  ProjectWorkerEntry,
  'enable_network' | 'enable_secrets' | 'enable_exec' | 'enable_eval' | 'enable_build'
>;

export const ALLOWED_CAPABILITY_KEYS: (keyof AllowedCapabilities)[] = [
  'enable_network',
  'enable_secrets',
  'enable_exec',
  'enable_eval',
  'enable_build',
];

export const ALL_ALLOWED: AllowedCapabilities = {
  enable_network: true,
  enable_secrets: true,
  enable_exec: false,
  enable_eval: true,
  enable_build: true,
};

export function changedCapabilities(
  before: AllowedCapabilities,
  after: AllowedCapabilities,
): Partial<AllowedCapabilities> {
  return Object.fromEntries(ALLOWED_CAPABILITY_KEYS.filter((k) => before[k] !== after[k]).map((k) => [k, after[k]]));
}

export type WorkerRegistrationSettings = Pick<ProjectWorkerEntry, 'can_manage_workers' | 'max_added_workers'>;

export const NEW_REGISTRATION_DEFAULTS: WorkerRegistrationSettings = {
  can_manage_workers: false,
  max_added_workers: 50,
};

export function changedSettings(
  before: WorkerRegistrationSettings,
  after: WorkerRegistrationSettings,
): Partial<WorkerRegistrationSettings> {
  const keys: (keyof WorkerRegistrationSettings)[] = ['can_manage_workers', 'max_added_workers'];
  return Object.fromEntries(keys.filter((k) => before[k] !== after[k]).map((k) => [k, after[k]]));
}

export function getMaxValueError(settings: WorkerRegistrationSettings): string | null {
  const max = settings.max_added_workers;
  const valid = Number.isInteger(max) && max >= 0 && max <= 1000;
  return !settings.can_manage_workers || valid ? null : 'Enter a number from 0 to 1000.';
}

export interface WorkerListEntry {
  worker_id: string;
  display_name?: string | null;
  via?: ProxyWorker | null;
  connected?: boolean;
  requested_by_admin?: boolean;
  live?: {
    draining: boolean;
    assigned_job_count: number;
    max_concurrent_builds: number;
    disk_almost_full?: boolean;
  } | null;
}

export interface ProxyWorkerGroup<T extends WorkerListEntry> {
  worker: T;
  added: T[];
}

export function groupWorkersByProxy<T extends WorkerListEntry>(workers: T[]): ProxyWorkerGroup<T>[] {
  const proxies = new Set(workers.filter((w) => !w.via).map((w) => w.worker_id));
  return workers
    .filter((w) => !w.via || !proxies.has(w.via.worker_id))
    .map((worker) => ({
      worker,
      added: worker.via ? [] : sortProxyWorkers(getWorkersAddedByProxy(workers, worker.worker_id)),
    }));
}

export function getWorkersAddedByProxy<T extends WorkerListEntry>(workers: T[], proxyId: string): T[] {
  return workers.filter((w) => w.via?.worker_id === proxyId);
}

function sortProxyWorkers<T extends WorkerListEntry>(workers: T[]): T[] {
  const name = (w: T) => w.display_name ?? w.worker_id;
  return [...workers].sort(
    (a, b) => workerStateUrgencyRank(a) - workerStateUrgencyRank(b) || name(a).localeCompare(name(b), undefined, { numeric: true }),
  );
}

function workerStateUrgencyRank(worker: WorkerListEntry): number {
  const { offline, diskFull, draining } = countAddedWorkerStatesAndJobs([worker]);
  if (offline) return 0;
  if (diskFull) return 1;
  return draining ? 2 : 3;
}

export interface WorkerCounts {
  total: number;
  offline: number;
  draining: number;
  diskFull: number;
  runningJobs: number;
  maximumJobs: number;
}

export function countAddedWorkerStatesAndJobs(workers: WorkerListEntry[]): WorkerCounts {
  const count = (matches: (w: WorkerListEntry) => boolean | undefined) => workers.filter(matches).length;
  const sum = (jobs: (live: NonNullable<WorkerListEntry['live']>) => number) =>
    workers.reduce((total, w) => total + (w.live ? jobs(w.live) : 0), 0);
  return {
    total: workers.length,
    offline: count((w) => w.connected === false),
    draining: count((w) => w.requested_by_admin || w.live?.draining),
    diskFull: count((w) => w.live?.disk_almost_full),
    runningJobs: sum((live) => live.assigned_job_count),
    maximumJobs: sum((live) => live.max_concurrent_builds),
  };
}

export function runningJobsText(worker: WorkerListEntry, added: WorkerListEntry[] = []): string | null {
  if (![worker, ...added].some((w) => w.live)) return null;
  const { runningJobs, maximumJobs } = countAddedWorkerStatesAndJobs(added.length > 0 ? added : [worker]);
  return `${runningJobs} / ${maximumJobs}`;
}
