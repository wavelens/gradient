/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Observable, catchError, concatMap, filter, interval, map, of, startWith, take } from 'rxjs';
import type { GitHostConnectionSummary } from '@core/models';

const INSTALLATION_CHECK_INTERVAL_MILLISECONDS = 2000;
const INSTALLATION_CHECK_ATTEMPTS = 8;

export function waitForConnectionByInstallation(
  approveAsInstaller: (installationId: number) => Observable<boolean>,
  listConnections: () => Observable<GitHostConnectionSummary[]>,
  installationId: number,
): Observable<GitHostConnectionSummary> {
  return interval(INSTALLATION_CHECK_INTERVAL_MILLISECONDS).pipe(
    startWith(-1),
    take(INSTALLATION_CHECK_ATTEMPTS),
    concatMap(() => approveAsInstaller(installationId).pipe(catchError(() => of(false)))),
    concatMap(() => listConnections().pipe(catchError(() => of<GitHostConnectionSummary[]>([])))),
    map((list) => list.find((connection) => connection.github_installation_id === installationId)),
    filter((connection): connection is GitHostConnectionSummary => !!connection),
    take(1),
  );
}

export function parseInstallationId(value: string | null): number | null {
  const installationId = Number(value);
  return Number.isInteger(installationId) && installationId > 0 ? installationId : null;
}
