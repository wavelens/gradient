/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { KeyOrWorkerWithAccessToProjectOrCache, ResourceKind } from '@core/models';
import type { CheckGroup } from '@shared/ui';

const groupHeadingByKind = new Map<ResourceKind, string>([
  ['api_key', 'API Keys'],
  ['ssh_key', 'SSH Keys'],
  ['worker', 'Workers'],
]);

export function getKindIdCheckboxValue(row: Pick<KeyOrWorkerWithAccessToProjectOrCache, 'kind' | 'id'>): string {
  return `${row.kind}:${row.id}`;
}

export function buildRemovalCheckboxGroups(
  rows: readonly KeyOrWorkerWithAccessToProjectOrCache[],
  username: string,
  deletableKinds: readonly ResourceKind[],
): CheckGroup[] {
  return Array.from(groupHeadingByKind, ([kind, label]) => ({
    label,
    items: rows
      .filter((row) => row.kind === kind && row.created_by === username)
      .map((row) => {
        const description = row.managed
          ? 'Managed by the server configuration'
          : deletableKinds.includes(kind)
            ? undefined
            : "Your role can't delete this";
        return { value: getKindIdCheckboxValue(row), label: row.name, description, disabled: description !== undefined };
      }),
  })).filter((group) => group.items.length > 0);
}
