/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { AnswerGroup, AnswerScope, ReleaseVersion } from '@core/models';
import { joinNamesWithMoreCount } from '@shared/text';

function formatAnswerScope(scope: AnswerScope, others: string): string {
  switch (scope.type) {
    case 'all_products':
      return 'All products of this project';
    case 'this_release_only':
      return others ? `This release, also ${others}` : 'Only this release';
    case 'this_release_and_later': {
      const text = scope.below_version ? `This release and later versions below ${scope.below_version}` : 'This release and later ones';
      return others ? `${text}, also ${others}` : text;
    }
  }
}

type ReleasesOfAnswer = Pick<AnswerGroup, 'release_scope' | 'other_releases'>;

function getReleasesOfNewAnswer(release: string, selectedReleases: readonly string[], releasesByVersion: readonly ReleaseVersion[]): ReleasesOfAnswer {
  const selected = new Set([release, ...selectedReleases]);
  const highest = releasesByVersion.filter(({ version }) => version).at(-1);
  const isSaved = ({ id, version }: ReleaseVersion) => selected.has(id) || (!version && !!highest && selected.has(highest.id));
  const own = releasesByVersion.findIndex(({ id }) => id === release);
  const limit = releasesByVersion.findIndex((other, index) => index > own && !isSaved(other));
  const isInScope = (index: number) => index >= own && (limit < 0 || index < limit);
  return {
    release_scope: { type: 'this_release_and_later', below_version: releasesByVersion[limit]?.version ?? null },
    other_releases: releasesByVersion.filter((other, index) => isSaved(other) && !isInScope(index)).map(({ version }) => version ?? null),
  };
}

export function getReleaseScopeText(
  scope: AnswerScope,
  { release, releasesByVersion }: { release: string; releasesByVersion: readonly ReleaseVersion[] },
  selectedReleases: readonly string[],
): string {
  if (scope.type === 'all_products' || !selectedReleases.length) return formatAnswerScope(scope, '');
  return getSavedAnswerScopeText(getReleasesOfNewAnswer(release, selectedReleases, releasesByVersion));
}

export function getSavedAnswerScopeText({ release_scope: scope, other_releases: others }: ReleasesOfAnswer): string {
  return formatAnswerScope(scope, joinNamesWithMoreCount(others.map((version) => version ?? 'the next release')));
}
