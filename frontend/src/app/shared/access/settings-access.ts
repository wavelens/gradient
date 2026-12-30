/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { Permission, UserInfoResponse, WithPermissions } from '@core/models';
import { isViewerCacheMember, isViewerProjectMember } from './request-if-member';

const projectSettingsChangePermissions: readonly Permission[] = [
  'manageProjectSettings',
  'deleteProject',
  'manageMembers',
  'manageRoles',
  'manageIntegrations',
  'manageWorkers',
  'manageSubscriptions',
  'manageSshKey',
  'manageProjectApiAndLoginKeys',
  'manageWebhooks',
  'manageNotices',
  'editProducts',
];

const taskSettingsChangePermissions: readonly Permission[] = ['editTask', 'manageTriggers', 'manageActions'];

export function canOpenProjectSettings(projectOrTask: Pick<WithPermissions<Permission>, 'permissions'> | null | undefined): boolean {
  return projectSettingsChangePermissions.some((permission) => projectOrTask?.permissions.includes(permission));
}

export function getSettingsButtonTarget(project: Pick<WithPermissions<Permission>, 'permissions'>): 'settings' | 'sbom' {
  const usable = projectSettingsChangePermissions.filter((permission) => project.permissions.includes(permission));
  return usable.length === 1 && usable[0] === 'editProducts' ? 'sbom' : 'settings';
}

export function canOpenTaskSettings(task: Pick<WithPermissions<Permission>, 'permissions'> | null | undefined): boolean {
  return taskSettingsChangePermissions.some((permission) => task?.permissions.includes(permission));
}

export function canOpenProjectMembersPage(project: Parameters<typeof isViewerProjectMember>[0], user: UserInfoResponse | null | undefined): boolean {
  return isViewerProjectMember(project) || user?.superuser === true;
}

export function canOpenCacheMembersPage(cache: Parameters<typeof isViewerCacheMember>[0], user: UserInfoResponse | null | undefined): boolean {
  return isViewerCacheMember(cache) || user?.superuser === true;
}
