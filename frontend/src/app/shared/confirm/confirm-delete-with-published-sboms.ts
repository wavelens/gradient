/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Observable, catchError, map, of, switchMap, throwError } from 'rxjs';
import { ApiError } from '@core/services/api.service';
import { plural } from '@shared/text';
import type { ConfirmRequest, ConfirmService } from './confirm.service';

function explainPublishedSbomDeleteError(error: unknown, kind: 'task' | 'project'): unknown {
  if (!(error instanceof ApiError) || error.status !== 403 || !error.missingPermissions.includes('editProducts')) return error;
  return new ApiError(
    `This ${kind} has published SBOMs. Only members with the permission "edit products" can delete them. Ask an admin of this project.`,
    error.status,
  );
}

export function confirmDeleteWithPublishedSboms(
  confirm: ConfirmService,
  kind: 'task' | 'project',
  request: Omit<ConfirmRequest, 'action' | 'checkboxLabel'>,
  remove: (publishedSbomCount: number) => Observable<unknown>,
): Observable<void> {
  const confirmDeleteSboms = (count: number): Observable<void> => confirm.confirm({
    ...request,
    ...(count > 0 && {
      consequence: `Customers can download the ${plural(count, 'published SBOM')} for this ${kind}. Deleting the ${kind} can remove ${count === 1 ? 'it' : 'them'} too.`,
      checkboxLabel: count === 1 ? 'Delete it too' : 'Delete them too',
    }),
    action: () => remove(count).pipe(
      map(() => null),
      catchError((error: unknown) => {
        const publishedSbomCount = error instanceof ApiError ? error.publishedSbomCount : undefined;
        return publishedSbomCount === undefined ? throwError(() => explainPublishedSbomDeleteError(error, kind)) : of(publishedSbomCount);
      }),
    ),
  }).pipe(switchMap((newCount) => (newCount === null ? of(undefined) : confirmDeleteSboms(newCount))));
  return confirmDeleteSboms(0);
}
