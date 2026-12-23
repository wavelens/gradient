/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ApiPath, apiPath } from '../services/api-path';

export type NoticeScopeRef = { kind: 'server' } | { kind: 'project'; name: string } | { kind: 'cache'; name: string };

export function noticesBase(scope: NoticeScopeRef): ApiPath {
  switch (scope.kind) {
    case 'server':
      return apiPath`admin/notices`;
    case 'project':
      return apiPath`projects/${scope.name}/notices`;
    case 'cache':
      return apiPath`caches/${scope.name}/notices`;
  }
}

export function getActiveNoticesPath(scope: NoticeScopeRef): ApiPath {
  return scope.kind === 'server' ? apiPath`notices` : apiPath`${noticesBase(scope)}/active`;
}
