/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Observable, catchError, map, of, throwError } from 'rxjs';
import type { PublishedSbom, ReleaseSummary } from '@core/models';
import { ApiError } from '@core/services/api.service';
import type { SbomApiService } from '@core/services/sbom-api.service';
import { unreadLockFilesText } from '@shared/releases';
import type { SbomChangeSender } from '../sbom-change-sender';

const noAnswerText = 'The server did not answer. Look at Published versions before you publish again.';
export const releaseChangedText = 'Another person or a newer build changed this release. Check the values and publish again.';

export function publishBlockReason(
  { state, published, changed_since_published: isChanged, reading_newer_build: readsNewerBuild }: ReleaseSummary,
  packagesBeingRead: boolean,
  unreadLockFiles: readonly string[],
): string | null {
  switch (state.type) {
    case 'failed':
      return 'Failed to read the packages';
    case 'build_removed':
      return 'Someone deleted the build for this release.';
    case 'no_finished_build':
    case 'waiting':
    case 'reading':
      return 'Packages still load.';
    case 'ready':
      if (readsNewerBuild) return 'Loading a new build';
      if (packagesBeingRead) return 'Packages still load.';
      if (unreadLockFiles.length) return unreadLockFilesText(unreadLockFiles);
      return published && !isChanged ? `Nothing changed since SBOM ${published.document_version}` : null;
  }
}

export function publishOrCheckPublished(
  api: Pick<SbomApiService, 'listPublishedSbomVersions'>,
  changeSender: Pick<SbomChangeSender, 'publish'>,
  release: Pick<ReleaseSummary, 'id' | 'published'>,
  request: Parameters<SbomChangeSender['publish']>[0],
): Observable<PublishedSbom> {
  const knownVersion = release.published?.document_version ?? 0;
  return changeSender.publish(request).pipe(
    catchError((error: unknown) => {
      const isRefused = error instanceof ApiError && !error.isReplyLost;
      if (isRefused && error.code !== 'nothing_changed') return throwError(() => error);
      const failure = isRefused ? error : new ApiError(noAnswerText, error instanceof ApiError ? error.status : 0);
      return api.listPublishedSbomVersions(release.id).pipe(
        catchError(() => of<PublishedSbom[]>([])),
        map(([newest]) => {
          if (newest?.document_version > knownVersion) return newest;
          throw failure;
        }),
      );
    }),
  );
}
