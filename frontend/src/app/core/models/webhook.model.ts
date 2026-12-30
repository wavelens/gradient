/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ApiPath, apiPath } from '../services/api-path';

export type WebhookScopeRef =
  | { kind: 'project'; name: string }
  | { kind: 'cache'; name: string }
  | { kind: 'team'; name: string }
  | { kind: 'instance' };

/** Events that the server can deliver to notifications for each scope. Events belong to a project, cache, or team. Those owners route their events. Instance notifications receive all events, including personal events such as login. */
export const eventNamePrefixesByNotificationScope: Record<Exclude<WebhookScopeRef['kind'], 'instance'>, readonly string[]> = {
  project: [
    'build', 'evaluation', 'exec_job', 'task', 'release', 'product', 'cache.subscription', 'team.grant', 'team.request',
    'project.update', 'project.star', 'project.unstar', 'project.member', 'project.invitation', 'project.role', 'project.webhook',
  ],
  cache: ['cache', 'team.grant', 'team.request'],
  team: ['team.worker', 'team.webhook', 'worker.demand'],
};

export function webhooksBase(scope: WebhookScopeRef): ApiPath {
  switch (scope.kind) {
    case 'project':
      return apiPath`projects/${scope.name}/webhooks`;
    case 'cache':
      return apiPath`caches/${scope.name}/webhooks`;
    case 'team':
      return apiPath`teams/${scope.name}/webhooks`;
    case 'instance':
      return apiPath`admin/webhooks`;
  }
}
