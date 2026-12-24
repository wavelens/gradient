/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { DeviceRequest, EvaluationStatus, ExecJobStatus, ExecJobSummary, ExecUnmet, GuestSize } from '@core/models';
import type { MenuItem } from '@gradient/ui/ui';
import type { ConfirmRequest } from '@shared/confirm';
import type { Observable } from 'rxjs';
import { links } from '@shared/routing';
import { buildAttemptEndReasonLabel } from '@shared/evaluation';

export function abortExecJobConfirm<T>(target: string, action: () => Observable<T>, force = false): ConfirmRequest<T> {
  return {
    title: force ? 'Force Abort Exec Job' : 'Abort Exec Job',
    target,
    consequence: force
      ? 'Exec jobs in a phase marked to finish on abort stop at once, in the middle of that phase.'
      : 'Abort requests stop the program and delete the VM. Phases set to finish on abort run to completion first.',
    confirmLabel: force ? 'Force Abort' : 'Abort',
    failure: 'Failed to abort the exec job.',
    severity: 'danger',
    action,
  };
}

export const EXEC_JOB_STATUS_LABEL: Record<ExecJobStatus, string> = {
  created: 'Waiting for builds',
  queued: 'Queued',
  starting: 'Starting',
  running: 'Running',
  completed: 'Completed',
  failed: 'Failed',
  aborted: 'Aborted',
};

export function getExecJobStatusBadgeLabel(job: Pick<ExecJobSummary, 'status' | 'waiting_reason' | 'end_reason'>): string {
  if (job.status === 'failed' && job.end_reason) return buildAttemptEndReasonLabel(job.end_reason);
  return job.waiting_reason?.kind === 'manual_start' ? 'Manual' : EXEC_JOB_STATUS_LABEL[job.status];
}

const STATUSES_BEFORE_EXEC_JOBS_EXIST = new Set<EvaluationStatus>(['Queued', 'Waiting', 'Fetching', 'EvaluatingFlake', 'EvaluatingDerivation']);

export function execJobsMayStillAppear(status: EvaluationStatus | null): boolean {
  return status !== null && STATUSES_BEFORE_EXEC_JOBS_EXIST.has(status);
}

export function isExecJobWaitingToStart(status: ExecJobStatus): boolean {
  return status === 'created' || status === 'queued';
}

export function isOpenExecJob(status: ExecJobStatus): boolean {
  return isExecJobWaitingToStart(status) || hasExecTerminal(status);
}

export function hasExecTerminal(status: ExecJobStatus): boolean {
  return status === 'starting' || status === 'running';
}

export function getAbortLabel(job: Pick<ExecJobSummary, 'abort_requested_at'>): string {
  return job.abort_requested_at == null ? 'Abort' : 'Force Abort';
}

export interface ExecJobMenuActions {
  terminal: Pick<MenuItem, 'routerLink' | 'command'>;
  abort: () => void;
}

export function execJobMenu(
  job: Pick<ExecJobSummary, 'status' | 'dispatched_job' | 'cluster_job' | 'abort_requested_at'>,
  canTrigger: boolean,
  actions: ExecJobMenuActions,
): MenuItem[] {
  const { status } = job;
  const jobLink = links.boardJobOrCluster(job.dispatched_job, job.cluster_job);
  return [
    ...(jobLink ? [{ label: 'Show job', icon: 'work', routerLink: jobLink }] : []),
    ...(hasExecTerminal(status) ? [{ label: 'Terminal', icon: 'terminal', ...actions.terminal }] : []),
    ...(isOpenExecJob(status) && canTrigger ? [{ label: getAbortLabel(job), icon: 'stop_circle', command: actions.abort }] : []),
  ];
}

export function deviceLabel(device: DeviceRequest): string {
  return device.count === 1 ? device.name : `${device.name}:${device.count}`;
}

export function cpusLabel(cpus: number): string {
  return cpus === 1 ? '1 CPU' : `${cpus} CPUs`;
}

function guestSizeParts(size: GuestSize): string[] {
  return [
    ...(size.cpus > 0 ? [cpusLabel(size.cpus)] : []),
    ...(size.memory_mb > 0 ? [`${size.memory_mb} MB memory`] : []),
    ...(size.disk_mb > 0 ? [`${size.disk_mb} MB disk`] : []),
  ];
}

export function guestSizeLabel(size: GuestSize): string {
  return guestSizeParts(size).join(' · ');
}

export function unmetParts(unmet: ExecUnmet): string[] {
  return [
    ...(unmet.architecture ? [`architecture ${unmet.architecture}`] : []),
    ...unmet.labels.map((label) => `label ${label}`),
    ...unmet.devices.map(deviceLabel),
    ...(unmet.guest ? guestSizeParts(unmet.guest) : []),
    ...unmet.mounts.map((mount) => `mount ${mount}`),
    ...(unmet.nodes > 1
      ? [`${unmet.nodes} workers ${unmet.zone_workers_across_servers ? 'connected to the same server instance' : 'in one zone'}`]
      : []),
    ...(unmet.custom_image ? ['a worker that allows custom images'] : []),
    ...(unmet.secrets ?? []).map((name) => `worker secret ${name}`),
    ...(unmet.network ? ['a worker that allows network'] : []),
    ...(unmet.ssh ? ['a worker that allows SSH'] : []),
    ...(unmet.ports ?? []).map((port) => `port ${port}`),
    ...(unmet.unapproved_fork_vm_missing
      ? ['a worker with virtual machines or approval of this pull request']
      : []),
  ];
}
