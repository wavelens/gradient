/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { EvaluationSummary, ProductResponse, ReleaseReadFailure, ReleaseState, ReleaseSummary } from '@core/models';
import { commitLabel } from '@shared/evaluation/commit';
import type { StatusPhase } from '@shared/evaluation/status-phase';
import { clockTime, joinNamesWithMoreCount, monthDay, monthDayClockTime, plural, serverTime, toDisplayFilePaths } from '@shared/text';
import { suggestVersionFromRef } from './release-version';

export type ReleaseStateAction = 'add-trigger' | 'open-evaluation' | 'use-another-build' | 'open-product-settings' | 'try-again';

export interface ReleaseStateNote {
  text: string;
  actions: readonly ReleaseStateAction[];
}

export interface ReleaseStateTexts {
  label: string;
  phase: StatusPhase;
  detail: ReleaseStateNote | null;
}

export const storePathWithoutPackageText = 'At least one store path of this release has no known package';

export type NextReleaseBranch = Pick<ProductResponse, 'next_release_branch' | 'builds_next_release_branch'>;

function note(text: string, ...actions: ReleaseStateAction[]): ReleaseStateNote {
  return { text, actions };
}

function texts(phase: StatusPhase, label: string, detail: ReleaseStateNote | null = null): ReleaseStateTexts {
  return { label, phase, detail };
}

function actionsAfterFailure(failure: ReleaseReadFailure, numbered: boolean): ReleaseStateAction[] {
  switch (failure) {
    case 'NotBuilt': return ['open-evaluation', numbered ? 'use-another-build' : 'open-product-settings'];
    case 'FilesNotReadable': return numbered ? ['use-another-build'] : [];
    case 'ReadingError': return ['try-again'];
  }
}

export function getReleaseHeading(release: Pick<ReleaseSummary, 'version'>): string {
  return release.version ?? 'Next release';
}

export function isReadyReleaseWithUnknownPackage(state: ReleaseState): boolean {
  return state.type === 'ready' && !state.open_questions && !state.has_unread_lock_files && !state.all_packages_known;
}

export function getReleaseStateDisplay(release: Pick<ReleaseSummary, 'version' | 'state'>, product: NextReleaseBranch): ReleaseStateTexts {
  const { state } = release;
  const numbered = !!release.version;
  const branch = product.next_release_branch;
  switch (state.type) {
    case 'no_finished_build':
      return product.builds_next_release_branch
        ? texts('queued', 'Waiting', note(`No finished build of ${branch} yet`))
        : texts('action-needed', 'Not built', note(`No trigger builds ${branch}.`, 'add-trigger'));
    case 'build_removed':
      return texts('failure', 'Build deleted', numbered ? note('', 'use-another-build') : note(`Updated with the next build of ${branch}`));
    case 'waiting':
      return state.no_worker
        ? texts('queued', 'Waiting', note('No connected worker can read SBOM data. Update a worker.'))
        : texts('queued', 'Queued', note('Waiting for a worker'));
    case 'reading':
      return texts('running', 'Reading', state.total ? note(`${state.done} of ${state.total} packages`) : null);
    case 'failed':
      return texts('failure', 'Failed', note(state.message, ...actionsAfterFailure(state.failure, numbered)));
    case 'ready':
      if (isReadyReleaseWithUnknownPackage(state)) return texts('action-needed', 'Incomplete');
      if (state.open_questions_can_change && (state.open_questions || state.has_unread_lock_files)) return texts(state.open_questions ? 'action-needed' : 'queued', `${state.open_questions} to fix so far`);
      return state.open_questions ? texts('action-needed', `${state.open_questions} to fix`) : texts('success', 'Complete');
  }
}

export function releaseStateNotes(release: ReleaseSummary): ReleaseStateNote[] {
  const notes: ReleaseStateNote[] = [];
  const unreadable = release.failed_newest_commit;
  if (release.reading_newer_build) notes.push(note('Reading a newer build'));
  if (unreadable?.failure === 'NotBuilt') {
    notes.push(note(`${unreadable.message} in ${commitLabel(unreadable.commit)}`, 'open-product-settings'));
  } else if (unreadable) {
    notes.push(note(`${commitLabel(unreadable.commit)} could not be read: ${unreadable.message}`, 'try-again'));
  }
  if (release.uses_older_tag_build) notes.push(note('The tag was built again', 'use-another-build'));
  if (release.unlisted_reason) notes.push(note(`Hidden from customer page: ${release.unlisted_reason}`));
  return notes;
}

export function unreadLockFilesText(paths: readonly string[]): string | null {
  if (!paths.length) return null;
  return `The server hasn't read ${paths.length === 1 ? 'this lock file' : 'these lock files'} yet: ${joinNamesWithMoreCount(toDisplayFilePaths(paths))}. Packages can be missing until then.`;
}

export function newQuestionsSinceSbomText({ state, published }: Pick<ReleaseSummary, 'state' | 'published'>): string | null {
  if (state.type !== 'ready' || state.open_questions_can_change || !published || state.open_questions <= published.open_questions) return null;
  return published.open_questions
    ? `${state.open_questions} open questions, SBOM ${published.document_version} was published with ${published.open_questions}`
    : `${plural(state.open_questions, 'new question')} since SBOM ${published.document_version}`;
}

export function isReleaseToFix(release: ReleaseSummary, product: NextReleaseBranch): boolean {
  const publishedIncomplete = !!release.published && !release.changed_since_published && isReadyReleaseWithUnknownPackage(release.state);
  return !publishedIncomplete && ['action-needed', 'failure'].includes(getReleaseStateDisplay(release, product).phase);
}

export function countReleasesToFix(releases: readonly ReleaseSummary[], product: NextReleaseBranch): number {
  const newest = releases.find(({ version }) => version);
  return releases.filter((release) => (!release.version || release === newest || !release.published) && isReleaseToFix(release, product)).length;
}

export function releasesToFixText(releases: readonly ReleaseSummary[], product: NextReleaseBranch): string | null {
  const count = countReleasesToFix(releases, product);
  return count ? `${plural(count, 'release')} to fix` : null;
}

export function builtFromText(ref: string | null | undefined, commit: string | null | undefined): string | null {
  if (!ref) return commit ? `commit ${commitLabel(commit)}` : null;
  return suggestVersionFromRef(ref, []) || !commit ? ref : `${ref}, ${commitLabel(commit)}`;
}

export function builtFromLabel(evaluation: Pick<EvaluationSummary, 'git_ref' | 'commit' | 'created_at'>, now = Date.now()): string {
  const { created_at: at } = evaluation;
  const time = monthDay(at) === monthDay(now) ? `today ${clockTime(at)}` : monthDayClockTime(at);
  return [builtFromText(evaluation.git_ref, evaluation.commit), time].filter(Boolean).join(', ');
}

export function publishedDayText({ published_at: at }: NonNullable<ReleaseSummary['published']>, now = Date.now()): string {
  const year = serverTime(at).getFullYear();
  return year === new Date(now).getFullYear() ? monthDay(at) : `${monthDay(at)}, ${year}`;
}
