/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type {
  InstanceContextView,
  JobEstimateView,
  WorkerContextView,
} from '@core/services/board.service';
import { formatMebibytes } from '@shared/text';

export interface EstimateRowExplanations {
  cores: string;
  ram: string;
  buildTime: string;
}

function plural(count: number, noun: string): string {
  return `${count} ${noun}${count === 1 ? '' : 's'}`;
}

function coresExplanation(estimate: JobEstimateView, worker: WorkerContextView): string {
  const cores = plural(estimate.cores, 'core');
  const reason = estimate.core_count_reason;
  if (reason == null) return `The scoring policy did not select a core count. Estimates use the ${cores} reference.`;
  if (typeof reason === 'object') return reason.custom_policy;
  switch (reason) {
    case 'all_cores':
      return `The build got all ${cores} that workers provide. Workers have ${plural(worker.cpu_count, 'CPU')}.`;
    case 'capped_for_out_of_memory':
      return `A previous build of this derivation ran out of memory with more cores. The scheduler put a limit of ${cores} on this build.`;
    case 'predicted_ram_too_high':
      return 'The predicted peak RAM with more cores is above the total RAM of the largest worker that the project can use. Fewer cores need less RAM.';
    case 'fits_free_ram':
      return `More cores bring predicted peak RAM above the free RAM of the worker (${formatMebibytes(worker.ram_free_mb)}). The build can start now at ${cores} without waiting for RAM.`;
    case 'waits_for_free_ram':
      return `Even with ${cores}, predicted peak RAM is above the free RAM of this worker (${formatMebibytes(worker.ram_free_mb)}). The build can stay queued until enough RAM is free.`;
    case 'waits_for_larger_worker':
      return `The predicted peak RAM for ${cores} is higher than the total RAM of this worker (${formatMebibytes(worker.ram_total_mb)}). The build can wait for a larger worker that the project can use.`;
    case 'waits_for_more_memory': {
      const needed = formatMebibytes(typeof estimate.ram_need === 'object' ? estimate.ram_need.predicted : null);
      const offered = formatMebibytes(worker.ram_without_jobs_mb ?? worker.ram_total_mb * 0.8);
      return `An earlier build of this derivation ran out of memory. The next build needs a worker that can give it at least ${needed}. This worker can give at most ${offered}.`;
    }
    case 'runs_on_largest_ram_worker':
      return `Predicted peak RAM is above the free RAM of every worker, even with ${cores}. This worker is idle. The total RAM of this worker is the highest (${formatMebibytes(worker.ram_total_mb)}). The build can run here with ${cores} as a last resort.`;
  }
}

function predictionSource(estimate: JobEstimateView): string {
  return estimate.own_samples > 0
    ? `${plural(estimate.own_samples, 'earlier build')} of this derivation`
    : 'builds of packages with a similar name and inputs';
}

function ramExplanation(estimate: JobEstimateView, instance: InstanceContextView | null): string {
  const need = estimate.ram_need;
  if (need === 'negligible') return 'The outputs come from a cache or a download. The build reserves no RAM.';
  if (need === 'unmeasured') {
    const average = instance?.peak_ram_mb.w24h ?? instance?.peak_ram_mb.w1h ?? null;
    const shownAverage = average == null ? '' : ` (${formatMebibytes(average)})`;
    return `No earlier or similar build has a RAM measurement. The build reserves the average peak RAM of recent builds${shownAverage}.`;
  }
  if (estimate.ram_mb == null) return 'This build has no RAM estimate.';
  return `Predicted from ${predictionSource(estimate)}, scaled to ${plural(estimate.cores, 'core')}.`;
}

function buildTimeExplanation(estimate: JobEstimateView): string {
  if (estimate.build_ms == null) return 'No estimate of build time for this build.';
  return `Predicted from ${predictionSource(estimate)}, scaled to ${plural(estimate.cores, 'core')}.`;
}

export function getEstimateRowExplanations(
  estimate: JobEstimateView,
  worker: WorkerContextView,
  instance: InstanceContextView | null,
): EstimateRowExplanations {
  return {
    cores: coresExplanation(estimate, worker),
    ram: ramExplanation(estimate, instance),
    buildTime: buildTimeExplanation(estimate),
  };
}
