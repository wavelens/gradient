/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { BoardExecJob } from '@core/models';
import { commitLabel } from '@shared/evaluation';

export type JobKindName = 'eval' | 'build' | 'exec';

const KIND_NAMES: JobKindName[] = ['eval', 'build', 'exec'];

export const EVAL_KIND = KIND_NAMES.indexOf('eval');
export const EXEC_KIND = KIND_NAMES.indexOf('exec');
const BUILD_KIND = KIND_NAMES.indexOf('build');

export function jobKindName(kind: number): string {
  return KIND_NAMES[kind] ?? String(kind);
}

export function isPackageBuildJob(job: { kind: number; build_id?: string | null; derivation_build_id?: string | null }): boolean {
  return job.kind === BUILD_KIND && !!(job.derivation_build_id ?? job.build_id);
}

export function jobSubjectLabel(subject?: string | null, exec?: BoardExecJob | null): string {
  if (!exec) return subject ?? '-';
  const node = exec.nodes > 1 ? ` (node ${exec.node_index})` : '';
  return `${exec.entry_point}${node}`;
}

export function evaluationJobCommitLabel(job: { kind: number; commit?: string | null; commit_message?: string | null }): string | null {
  if (job.kind !== EVAL_KIND || !job.commit) return null;
  return job.commit_message ? `${commitLabel(job.commit)} ${job.commit_message}` : commitLabel(job.commit);
}

export function pendingJobPageId(row: { exec_job?: { id: string } | null; build_id?: string | null; evaluation_id: string }): string {
  return row.exec_job?.id ?? row.build_id ?? row.evaluation_id;
}

export interface BoardRow<T> {
  job: T;
  subJobs: number;
}

export function collapseClusters<T extends { cluster_job?: string | null }>(jobs: readonly T[]): BoardRow<T>[] {
  const rows: BoardRow<T>[] = [];
  const byCluster = new Map<string, BoardRow<T>>();
  for (const job of jobs) {
    const cluster = job.cluster_job;
    const seen = cluster ? byCluster.get(cluster) : undefined;
    if (seen) {
      seen.subJobs += 1;
      continue;
    }
    const row = { job, subJobs: 1 };
    if (cluster) byCluster.set(cluster, row);
    rows.push(row);
  }
  return rows;
}
