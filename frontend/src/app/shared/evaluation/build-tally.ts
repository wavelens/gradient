/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { BuildStatusCounts, EvaluationStatus } from '@core/models';
import { plural } from '@shared/text';
import { countBuildStatusesAfterEvaluationFinished } from './evaluation-build-view';

export interface BuildCounts {
  built: number;
  total: number;
  failed: number;
  blocked: number;
  aborted: number;
  building?: number;
  /** Building builds that are not entry points: the dependencies compiling under the packages. */
  buildingDependencies?: number;
  isDiscovering?: boolean;
}

export interface BuildTally extends BuildCounts {
  overall: number;
  counts: BuildStatusCounts;
}

export interface CountLineTextPiece {
  text: string;
  tone: 'built' | 'building' | 'failed' | 'blocked' | 'aborted';
}

/** One count line for the task page, the evaluation log and the summary. The single denominator includes every build that this evaluation needed to build. Substituted builds count only when nothing else needed a build, so the numbers match the bar. `buildingDependencies` is how many of the building builds are not entry points. */
export function buildTally(counts: BuildStatusCounts, evaluationStatus: EvaluationStatus, buildingDependencies = 0): BuildTally {
  const c = countBuildStatusesAfterEvaluationFinished(counts, evaluationStatus);
  const total = c.completed + c.failed + c.aborted + c.dependency_failed + c.building + c.queued;
  const isDiscovering = evaluationStatus === 'EvaluatingFlake' || evaluationStatus === 'EvaluatingDerivation';
  const settled = {
    failed: c.failed, blocked: c.dependency_failed, aborted: c.aborted,
    building: c.building, buildingDependencies: Math.min(c.building, Math.max(0, buildingDependencies)),
    isDiscovering, overall: total + c.substituted, counts: c,
  };
  return total === 0 ? { built: c.substituted, total: c.substituted, ...settled } : { built: c.completed, total, ...settled };
}

/** "27 building (26 dependencies)": the building builds, and how many of them are dependencies rather than packages. */
export function buildingCountText(building: number, dependencies = 0): string {
  return dependencies > 0 ? `${building} building (${plural(dependencies, 'dependency', 'dependencies')})` : `${building} building`;
}

export function getBuildCountTextPieces(counts: BuildCounts, unit?: string): CountLineTextPiece[] {
  const settled: [number, CountLineTextPiece['tone']][] = [[counts.failed, 'failed'], [counts.blocked, 'blocked'], [counts.aborted, 'aborted']];
  return [
    { text: `${counts.built} of ${counts.isDiscovering ? 'at least ' : ''}${unit ? plural(counts.total, unit) : counts.total} built`, tone: 'built' },
    ...(counts.building ? [{ text: buildingCountText(counts.building, counts.buildingDependencies), tone: 'building' as const }] : []),
    ...settled.filter(([count]) => count > 0).map(([count, tone]) => ({ text: `${count} ${tone}`, tone })),
  ];
}
