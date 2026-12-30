/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { PackageRow } from '@core/models';
import { dateTimeText } from '@shared/text';
import { productPackageId } from './open-sbom-questions-by-kind';

const buildDateVersion = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}/;

export function versionTextOf(packages: readonly Pick<PackageRow, 'id' | 'name' | 'version'>[]): (id: string) => string {
  const byId = new Map(packages.map((row) => [row.id, row]));
  const names = new Set<string>();
  const repeatedNames = new Set<string>();
  for (const { name } of packages) (names.has(name) ? repeatedNames : names).add(name);
  return (id) => {
    if (id === productPackageId) return '';
    const row = byId.get(id);
    const version = row?.version ?? /.@([^@]*)$/.exec(id)?.[1] ?? '';
    if (!buildDateVersion.test(version)) return version;
    return row && repeatedNames.has(row.name) ? dateTimeText(version) : '';
  };
}
