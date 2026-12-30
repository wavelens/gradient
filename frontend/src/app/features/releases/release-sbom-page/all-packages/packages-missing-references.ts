/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { PackageRow } from '@core/models';

export type PackageUnknownOrMissingFilter = 'all' | 'unknown_dependencies' | 'no_cpe_or_registry_address';

export const packageRowMatchCheckByFilter: Record<PackageUnknownOrMissingFilter, (row: PackageRow) => boolean> = {
  all: () => true,
  unknown_dependencies: ({ dependencies_unknown: isUnknown }) => isUnknown,
  no_cpe_or_registry_address: ({ lacks_cpe_and_registry: lacksBoth }) => lacksBoth,
};

const filterLabels: Record<PackageUnknownOrMissingFilter, string> = {
  all: 'All packages',
  unknown_dependencies: 'Unknown dependencies',
  no_cpe_or_registry_address: 'Without CPE or registry',
};

export function listMatchedFilterOptionsWithCounts(packages: readonly PackageRow[], chosen: PackageUnknownOrMissingFilter): { label: string; value: PackageUnknownOrMissingFilter }[] {
  const filters = Object.keys(filterLabels) as PackageUnknownOrMissingFilter[];
  return filters
    .map((value) => ({ value, count: packages.filter(packageRowMatchCheckByFilter[value]).length }))
    .filter(({ value, count }) => count || value === 'all' || value === chosen)
    .map(({ value, count }) => ({ value, label: `${filterLabels[value]} (${count})` }));
}
