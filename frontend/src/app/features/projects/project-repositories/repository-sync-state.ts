/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { AccessState, ProjectTaskRepositorySummary } from '@core/models';

export interface RepositorySyncBadge {
  label: string;
  severity: 'danger' | 'warning';
}

export function isOutsideStateFile(repository: ProjectTaskRepositorySummary, access: AccessState): boolean {
  return access.managed && !repository.managed;
}

export function repositorySyncBadge(repository: ProjectTaskRepositorySummary, access: AccessState): RepositorySyncBadge | null {
  if (isOutsideStateFile(repository, access)) return { label: 'Not in the state file', severity: 'warning' };
  if (repository.last_sync_failed) return { label: 'Sync failed', severity: 'danger' };
  return repository.sync_on_push ? null : { label: 'No sync on push', severity: 'warning' };
}

export function describePushSync(repository: ProjectTaskRepositorySummary): string {
  if (repository.sync_on_push) return 'Pushes on this connection start a sync.';
  if (repository.git_host_connection) return "This connection doesn't receive events for this repository. Pushes start no sync.";
  return repository.managed ? 'No connection in the state file. Pushes start no sync.' : 'Pushes start no sync.';
}
