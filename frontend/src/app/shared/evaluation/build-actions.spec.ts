/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import {
  canAbortBuild, canPrioritizeBuild, canReleaseEvaluation, canRetryBuild, getArtefactsMenuItemDisabledReason, getClosureMenuItemDisabledReason,
  getCreateReleaseMenuItemDisabledReason, getDownloadLogMenuItemDisabledReason, hasBuildOutput, showJobMenuItemDisabledReason,
} from './build-actions';

describe('build actions', () => {
  it('prioritizes only a pending build nobody prioritized yet', () => {
    expect(canPrioritizeBuild({ status: 'Queued', prioritized: false })).toBe(true);
    expect(canPrioritizeBuild({ status: 'Queued', prioritized: true })).toBe(false);
    expect(canPrioritizeBuild({ status: 'Completed', prioritized: false })).toBe(false);
  });

  it('aborts only a pending build of a running evaluation', () => {
    expect(canAbortBuild('Building', 'Building')).toBe(true);
    expect(canAbortBuild('Building', 'Created')).toBe(true);
    expect(canAbortBuild('Building', 'FailedPermanent')).toBe(false);
    expect(canAbortBuild('Aborted', 'Queued')).toBe(false);
  });

  it('retries a failed build inside a running evaluation', () => {
    expect(canRetryBuild('Building', 'FailedPermanent')).toBe(true);
    expect(canRetryBuild('Building', 'DependencyFailed')).toBe(true);
    expect(canRetryBuild('Building', 'Aborted')).toBe(true);
    expect(canRetryBuild('Building', 'Building')).toBe(false);
    expect(canRetryBuild('Building', 'Completed')).toBe(false);
  });

  it('never retries a single build of a finished evaluation', () => {
    expect(canRetryBuild('Failed', 'FailedTimeout')).toBe(false);
    expect(canRetryBuild('Aborted', 'Aborted')).toBe(false);
    expect(canRetryBuild('Completed', 'Aborted')).toBe(false);
  });

  it('explains that a skipped build has no log', () => {
    expect(getDownloadLogMenuItemDisabledReason('DependencyFailed')).toBe('Skipped - a dependency failed, so this build has no log.');
  });

  it('gives a reason for every build menu item it disables and none for a usable one', () => {
    expect(getArtefactsMenuItemDisabledReason('Building', true)).toBe('Artefacts are available after a successful build.');
    expect(getArtefactsMenuItemDisabledReason('Completed', false)).toBe('No stored artefacts for this build.');
    expect(getArtefactsMenuItemDisabledReason('Substituted', true)).toBeNull();
    expect(getClosureMenuItemDisabledReason('Completed')).toBeNull();
    expect(getDownloadLogMenuItemDisabledReason('FailedPermanent')).toBeNull();
    expect(showJobMenuItemDisabledReason(null, true, 'evaluation')).toBe('No job for this evaluation on the job board.');
    expect(showJobMenuItemDisabledReason('job-1', true, 'build')).toBeNull();
  });

  it('knows which builds have an output and which evaluations can become a release', () => {
    expect(['Completed', 'Substituted', 'Building', 'FailedPermanent'].map(hasBuildOutput)).toEqual([true, true, false, false]);
    expect((['Completed', 'Failed', 'Aborted', 'Building'] as const).map(canReleaseEvaluation)).toEqual([true, true, false, false]);
  });

  it('says why a release cannot be made from an evaluation', () => {
    const finished = { pr_number: null, release_ready: true, status: 'Completed' as const };
    expect(getCreateReleaseMenuItemDisabledReason(finished)).toBeNull();
    expect(getCreateReleaseMenuItemDisabledReason({ ...finished, status: 'Failed' })).toBeNull();
    expect(getCreateReleaseMenuItemDisabledReason({ ...finished, pr_number: 4, release_ready: false })).toBe('Releases are not made from pull requests');
    expect(getCreateReleaseMenuItemDisabledReason({ ...finished, release_ready: false })).toBe('Releases are made from a commit of a branch or tag');
    expect(getCreateReleaseMenuItemDisabledReason({ ...finished, status: 'Building' })).toBe('This evaluation is still running');
    expect(getCreateReleaseMenuItemDisabledReason({ ...finished, status: 'Aborted' })).toBe('This evaluation was aborted');
  });
});
