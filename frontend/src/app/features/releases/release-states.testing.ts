/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { ProductResponse, ReleaseSummary } from '@core/models';

interface ReleaseStateCase {
  release: Partial<ReleaseSummary>;
  product?: Partial<ProductResponse>;
  text: string;
  actions: string[];
}

const noFinishedBuild: Partial<ReleaseSummary> = { version: null, evaluation: null, commit: null, state: { type: 'no_finished_build' } };

export const releaseStateCases: [string, ReleaseStateCase][] = [
  ['waiting', { release: { state: { type: 'waiting', no_worker: false } }, text: 'Waiting for a worker', actions: [] }],
  ['no worker', { release: { state: { type: 'waiting', no_worker: true } }, text: 'No connected worker can read SBOM data. Update a worker.', actions: [] }],
  ['no finished build', { release: noFinishedBuild, product: { builds_next_release_branch: true, next_release_branch: 'main' }, text: 'No finished build of main yet', actions: [] }],
  ['no trigger builds main', {
    release: noFinishedBuild,
    product: { builds_next_release_branch: false, next_release_branch: 'main', receives_git_host_events: true },
    text: 'No trigger builds main',
    actions: ['Add trigger'],
  }],
  ['reading', { release: { state: { type: 'reading', done: 40, total: 200 } }, text: '40 of 200 packages', actions: [] }],
  ['not built', {
    release: { evaluation: 'e1', state: { type: 'failed', failure: 'NotBuilt', message: 'gateway was not built' } },
    text: 'gateway was not built',
    actions: ['Open evaluation', 'Use another build'],
  }],
  ['files not readable', { release: { state: { type: 'failed', failure: 'FilesNotReadable', message: 'The files are gone' } }, text: 'The files are gone', actions: ['Use another build'] }],
  ['build removed', { release: { state: { type: 'build_removed' } }, text: 'Build deleted', actions: ['Use another build'] }],
  ['reading error', { release: { state: { type: 'failed', failure: 'ReadingError', message: 'Out of memory' } }, text: 'Out of memory', actions: ['Try again'] }],
];
