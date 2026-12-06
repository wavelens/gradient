/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

export type NoticeScopeRef = { kind: 'server' } | { kind: 'project'; name: string } | { kind: 'cache'; name: string };

export function noticesBase(scope: NoticeScopeRef): string {
  switch (scope.kind) {
    case 'server':
      return 'admin/notices';
    case 'project':
      return `projects/${encodeURIComponent(scope.name)}/notices`;
    case 'cache':
      return `caches/${encodeURIComponent(scope.name)}/notices`;
  }
}

export function getActiveNoticesPath(scope: NoticeScopeRef): string {
  return scope.kind === 'server' ? 'notices' : `${noticesBase(scope)}/active`;
}
