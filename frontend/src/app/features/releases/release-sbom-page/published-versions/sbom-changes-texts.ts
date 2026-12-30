/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type {
  BeforeAfterValue, ChangedDependencies, ChangedFileCounts, ChangedPackage, ChangedPackageField, ChangedPackageValue, PackagesWithChange, PublishedSbomChanges, PublishedSbomVersion, ValueChange,
} from '@core/models';

const fieldNames: Record<ChangedPackageField, string> = {
  name: 'name',
  version: 'version',
  license: 'license',
  declared_license: 'declared license',
  creator: 'creator',
  purl: 'package URL',
  cpe: 'CPE',
  source_url: 'source address',
  delivery: 'delivery',
  dependencies: 'dependencies',
  files: 'files',
};

const valueChangeNames: Record<ValueChange, string> = { added: 'New', removed: 'Removed', changed: 'Changed' };

const deliveryTexts: Readonly<Record<string, string>> = {
  delivered: 'Delivered',
  not_delivered: 'Needed, but not delivered',
  build_only: 'Needed only for the build',
};

export interface PackagesWithSameChange {
  packages: ChangedPackage[];
  texts: string[];
}

export interface PackageChangeGroup {
  title: string;
  packageCount: number;
  notListedPackageCount: number;
  rows: PackagesWithSameChange[];
}

function formatFieldChange(label: string, change: BeforeAfterValue | null | undefined): string[] {
  return change ? [`${label}: ${change.before ?? 'none'}, now ${change.after ?? 'none'}`] : [];
}

export function getSbomChangeCounts(changes: PublishedSbomChanges): string[] {
  const counts = [[changes.added_count, 'added'], [changes.removed_count, 'removed'], [changes.changed_count, 'changed']] as const;
  return counts.filter(([count]) => count > 0).map(([count, verb]) => `${count} ${verb}`);
}

export function formatChangeCounts(changes: PublishedSbomChanges): string {
  return getSbomChangeCounts(changes).join(', ') || describeReleaseChanges(changes).join(', ') || 'No changed packages';
}

export function changesSinceLabel(previousReleaseVersion: string | null | undefined, documentVersion: number): string {
  return `Changes since ${previousReleaseVersion ?? `SBOM ${documentVersion}`}`;
}

export function formatPublishedVersionLabel({ version, document_version: number }: PublishedSbomVersion, productVersions: PublishedSbomVersion[]): string {
  const publishedCount = productVersions.filter((other) => other.version === version).length;
  return publishedCount > 1 ? `${version} (SBOM ${number})` : version;
}

function describeFileCounts({ added, removed, changed }: ChangedFileCounts): string {
  const counts = [[added, 'added'], [removed, 'removed'], [changed, 'changed']] as const;
  return counts.filter(([count]) => count > 0).map(([count, verb]) => `${count} ${verb}`).join(', ');
}

function describeDependencies({ added, added_count, removed, removed_count }: ChangedDependencies): string[] {
  const lists = [['Added', added, added_count], ['Removed', removed, removed_count]] as const;
  return lists.filter(([, , count]) => count > 0).map(([verb, names, count]) => {
    const more = count > names.length ? ` and ${count - names.length} more` : '';
    return `${verb}: ${names.join(', ')}${more}`;
  });
}

function getValueChange({ before, after }: ChangedPackageValue): ValueChange {
  if (before == null) return 'added';
  return after == null ? 'removed' : 'changed';
}

function describePackageChange({ values, files, dependencies }: ChangedPackage, { field, change }: PackagesWithChange): string[] | null {
  if (field === 'files') return files ? [describeFileCounts(files)] : null;
  if (field === 'dependencies') return dependencies ? describeDependencies(dependencies) : null;
  const value = values.find((candidate) => candidate.field === field && getValueChange(candidate) === change);
  if (!value) return null;
  const shown = [value.before, value.after].filter((text) => text != null).map((text) => (field === 'delivery' ? deliveryTexts[text] ?? text : text));
  return [shown.join(', now ')];
}

export function groupPackagesByChange({ changed, packages_by_change }: PublishedSbomChanges): PackageChangeGroup[] {
  return packages_by_change.map((packagesWithChange) => {
    const rows = new Map<string, PackagesWithSameChange>();
    let listedPackageCount = 0;
    for (const changedPackage of changed) {
      const texts = describePackageChange(changedPackage, packagesWithChange);
      if (!texts) continue;
      const key = texts.join('\n');
      const row = rows.get(key) ?? { packages: [], texts };
      row.packages.push(changedPackage);
      rows.set(key, row);
      listedPackageCount += 1;
    }
    const { field, change, count } = packagesWithChange;
    return { title: `${valueChangeNames[change]} ${fieldNames[field]}`, packageCount: count, notListedPackageCount: count - listedPackageCount, rows: [...rows.values()] };
  });
}

export function describeReleaseChanges(changes: PublishedSbomChanges): string[] {
  const { exchange_reason: exchange } = changes;
  return [
    ...(exchange?.after ? [`Another build: ${exchange.after}`] : []),
    ...formatFieldChange('Manufacturer', changes.manufacturer),
    ...formatFieldChange('Contact for security problems', changes.security_contact),
    ...(changes.license_texts_changed ? ['License texts'] : []),
  ];
}
