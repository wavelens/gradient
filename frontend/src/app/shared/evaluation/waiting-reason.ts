/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { UrlTree } from '@angular/router';
import { Permission, UnmetRequirement, WaitingReason } from '@core/models';
import { unmetParts } from '@features/exec-jobs/exec-job-status';
import { links } from '@shared/routing';
import { formatMebibytes, plural } from '@shared/text';

export interface WaitingAccess {
  projectPermissions: readonly Permission[];
  manageWorkers: boolean;
  manageSubscriptions: boolean;
  canRunExecJob: boolean;
  superuser: boolean;
}

export function waitingAccessFrom(permissions: readonly Permission[], superuser: boolean, { canStartExecJob = false } = {}): WaitingAccess {
  return {
    projectPermissions: permissions,
    manageWorkers: permissions.includes('manageWorkers'),
    manageSubscriptions: permissions.includes('manageSubscriptions'),
    canRunExecJob: canStartExecJob && permissions.includes('runExecJob'),
    superuser,
  };
}

export type WaitingAction =
  | { kind: 'link'; label: string; icon: string; link: UrlTree }
  | { kind: 'start'; label: string; icon: string };

export interface WaitingExplanation {
  title: string;
  detail: string;
  requirements: string[];
  action: WaitingAction | null;
  hint: string | null;
  showProjectReadinessRows?: boolean;
}

const EVAL_WORKER_WAIT_TITLE: Record<Extract<WaitingReason, { kind: 'eval_workers' }>['capability'], string> = {
  network: 'Waiting for network worker',
  secrets: 'Waiting for worker with secrets',
  eval: 'Waiting for evaluation worker',
  exec: 'Waiting for exec worker',
};
const EXEC_WORKER_WAIT_TITLE = 'Waiting for exec worker';
const MANUAL_START_WAIT_TITLE = 'Waiting for manual start';
const EXEC_JOBS_WAIT_TITLE = 'Waiting for exec jobs';
const MORE_MEMORY_WAIT_TITLE = 'Waiting for more memory';
const freeDevicesWait = (workers: number) => `Waiting for free devices on ${plural(workers, 'worker')}`;

// Short wait reason for a row that already shows labels and devices as badges.
export function waitingReasonText(reason: WaitingReason | null | undefined): string | null {
  switch (reason?.kind) {
    case 'eval_workers':
      return EVAL_WORKER_WAIT_TITLE[reason.capability];
    case 'exec_workers': {
      const parts = unmetParts({ ...reason.unmet, labels: [], devices: [] });
      if (parts.length > 0) return `Needs ${parts.join(', ')}`;
      return reason.matching_workers > 0 ? freeDevicesWait(reason.matching_workers) : EXEC_WORKER_WAIT_TITLE;
    }
    case 'manual_start':
      return MANUAL_START_WAIT_TITLE;
    case 'exec_jobs':
      return EXEC_JOBS_WAIT_TITLE;
    case 'more_memory_workers':
      return MORE_MEMORY_WAIT_TITLE;
    default:
      return null;
  }
}

const ASK_FOR_WORKER ='Ask a project admin to register a worker that can meet the requirement.';

function workerAction(project: string, label = 'Register worker'): WaitingAction {
  return { kind: 'link', label, icon: 'construction', link: links.projectPage(project, 'workers') };
}

function cachesAction(project: string, label: string): WaitingAction {
  return { kind: 'link', label, icon: 'database', link: links.projectPage(project, 'caches') };
}

export function unmetRequirementLabel(req: UnmetRequirement): string {
  const features = req.required_features.length
    ? ` with feature${req.required_features.length === 1 ? '' : 's'} ${req.required_features.join(', ')}`
    : '';
  return `${req.architecture}${features} - ${plural(req.build_count, 'build')}`;
}

// All waiting reasons map to an explanation and a next action for the viewer in one place. The task, log, running-jobs and board pages all use that mapping.
export function explainWaiting(reason: WaitingReason | null | undefined, project: string, access: WaitingAccess): WaitingExplanation {
  const step = (allowed: boolean, action: WaitingAction, hint: string) =>
    allowed ? { action, hint: null } : { action: null, hint };
  const forWorkerAdmin = (action: WaitingAction, hint: string) => step(access.manageWorkers, action, hint);
  const forSubscriptionAdmin = (action: WaitingAction, hint: string) => step(access.manageSubscriptions, action, hint);
  const viewerIsProjectMember = access.projectPermissions.length > 0;

  switch (reason?.kind) {
    case undefined:
      return {
        title: 'Waiting for a worker',
        detail: 'Currently, no build worker is available. The evaluation can start again after a worker connection.',
        requirements: [],
        ...forWorkerAdmin(workerAction(project), ASK_FOR_WORKER),
      };
    case 'workers': {
      const architectures = reason.available_architectures.join(', ') || 'none';
      return {
        title: 'Waiting for a worker',
        detail: reason.connected_workers === 0
          ? 'This project has no connected workers.'
          : `${plural(reason.connected_workers, 'connected worker')} (${architectures}) can't build this evaluation.`,
        requirements: reason.unmet.map(unmetRequirementLabel),
        ...forWorkerAdmin(workerAction(project), ASK_FOR_WORKER),
        showProjectReadinessRows: viewerIsProjectMember && reason.connected_workers === 0,
      };
    }
    case 'eval_workers': {
      const work = {
        network: 'fetch the flake sources',
        secrets: 'fetch the flake sources with the project SSH key',
        eval: 'run the evaluation',
        exec: 'run exec jobs',
      }[reason.capability];
      return {
        title: EVAL_WORKER_WAIT_TITLE[reason.capability],
        detail: reason.connected_workers === 0
          ? `This project has no workers connected to ${work}.`
          : `${reason.connected_workers} ${reason.connected_workers === 1 ? 'worker is' : 'workers are'} connected, but none can ${work}.`,
        requirements: [],
        ...forWorkerAdmin(workerAction(project), ASK_FOR_WORKER),
        showProjectReadinessRows: viewerIsProjectMember && reason.connected_workers === 0,
      };
    }
    case 'no_cache':
      return {
        title: 'No writable cache',
        detail: 'A cache is necessary to store build results. Subscribe this project to a cache before the evaluation can run.',
        requirements: [],
        ...forSubscriptionAdmin(cachesAction(project, 'Add a cache'), 'Ask a project admin to subscribe this project to a cache.'),
        showProjectReadinessRows: viewerIsProjectMember,
      };
    case 'cache_storage_full':
      return {
        title: 'Cache storage full',
        detail: 'Every writable cache for this project is full. Free space or raise the limit before this evaluation can run.',
        requirements: [],
        ...forSubscriptionAdmin(cachesAction(project, 'Open cache subscriptions'),
          "Ask a project admin to free space in this project's cache or raise the limit."),
      };
    case 'draining':
      return {
        title: 'Instance draining',
        detail: 'The instance is draining. This evaluation resumes when draining is disabled or the server restarts.',
        requirements: [],
        ...step(access.superuser, { kind: 'link', label: 'View system health', icon: 'monitor_heart', link: links.board('health') },
          'Ask an instance admin to stop draining.'),
      };
    case 'graph_stuck':
      return {
        title: 'Restoring build graph',
        detail: `Workers are available, but ${reason.pending_shared_builds} ${reason.pending_shared_builds === 1 ? 'build is' : 'builds are'} blocked on dependencies. Recovering automatically.`,
        requirements: [],
        action: null,
        hint: null,
      };
    case 'upstream_caches': {
      const failing = reason.failing_upstream_caches.length > 0
        ? ` Not answering: ${reason.failing_upstream_caches.join(', ')}.`
        : '';
      return {
        title: 'Waiting for upstream cache',
        detail: `${reason.pending_shared_builds} ${reason.pending_shared_builds === 1 ? 'build waits' : 'builds wait'} for an answer from the upstream caches.${failing}`,
        requirements: [],
        ...forSubscriptionAdmin(cachesAction(project, 'Open cache subscriptions'),
          "Ask a cache admin to check the upstream caches for this project's cache."),
      };
    }
    case 'exec_workers': {
      const missing = unmetParts(reason.unmet);
      const hasConnectedWorkerMissingRequiredLabel = reason.connected_workers > 0 && reason.unmet.labels.length > 0;
      return {
        title: EXEC_WORKER_WAIT_TITLE,
        detail: missing.length === 0 && reason.matching_workers > 0
          ? `${freeDevicesWait(reason.matching_workers)}.`
          : 'No connected worker offers what the exec job needs.',
        requirements: missing,
        ...(hasConnectedWorkerMissingRequiredLabel
          ? forWorkerAdmin(workerAction(project, 'Add label to workers'), 'Ask a project admin to add the missing label to a worker.')
          : forWorkerAdmin(workerAction(project), ASK_FOR_WORKER)),
      };
    }
    case 'manual_start':
      return {
        title: MANUAL_START_WAIT_TITLE,
        detail: 'A person can start an exec job manually.',
        requirements: [],
        ...step(access.canRunExecJob, { kind: 'start', label: 'Run', icon: 'play_arrow' },
          'Ask a project member with permission to start runs to start the job.'),
      };
    case 'exec_jobs':
      return {
        title: EXEC_JOBS_WAIT_TITLE,
        detail: `Builds are complete. ${plural(reason.waiting_exec_jobs, 'exec job')} ${reason.waiting_exec_jobs === 1 ? 'waits' : 'wait'} to start.`,
        requirements: [],
        action: null,
        hint: null,
      };
    case 'more_memory_workers':
      return {
        title: MORE_MEMORY_WAIT_TITLE,
        detail: `${plural(reason.builds_waiting_for_memory, 'build')} ran out of memory. ${reason.builds_waiting_for_memory === 1 ? 'It needs' : 'They need'} a worker with at least ${formatMebibytes(reason.needed_free_memory_mb)} of free memory. The worker can be busy or not connected yet.`,
        requirements: [],
        ...forWorkerAdmin(workerAction(project), 'Ask a project admin to register a worker with more memory.'),
      };
  }
}
