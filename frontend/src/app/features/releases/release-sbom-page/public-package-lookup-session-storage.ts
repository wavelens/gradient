/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { PublicPackageValues } from './open-sbom-questions-by-kind';

const LOOKUP_RESULTS_KEY_PREFIX = 'gradient.public-package-lookup.';

function hasLicenseOrCreator({ license, creator }: PublicPackageValues): boolean {
  return !!license || !!creator;
}

function isPublicPackageLookupEntry(entry: unknown): entry is [string, PublicPackageValues] {
  if (!Array.isArray(entry) || typeof entry[0] !== 'string' || !entry[1]) return false;
  const { license, creator, creator_repository: repository } = entry[1] as Record<keyof PublicPackageValues, unknown>;
  return hasLicenseOrCreator(entry[1] as PublicPackageValues)
    && [license, creator, repository].every((value) => value === undefined || value === null || typeof value === 'string');
}

export function saveReleaseLookupResults(release: string, releaseStateKey: string, results: ReadonlyMap<string, PublicPackageValues>): void {
  try {
    const storedResults = [...results].filter(([, values]) => hasLicenseOrCreator(values));
    if (storedResults.length) sessionStorage.setItem(LOOKUP_RESULTS_KEY_PREFIX + release, JSON.stringify({ releaseStateKey, results: storedResults }));
    else sessionStorage.removeItem(LOOKUP_RESULTS_KEY_PREFIX + release);
  } catch {
    return;
  }
}

export function readReleaseLookupResults(release: string, releaseStateKey: string): ReadonlyMap<string, PublicPackageValues> {
  try {
    const stored = JSON.parse(sessionStorage.getItem(LOOKUP_RESULTS_KEY_PREFIX + release) ?? 'null') as { releaseStateKey?: unknown; results?: unknown } | null;
    const results = stored?.releaseStateKey === releaseStateKey && Array.isArray(stored.results) ? (stored.results as unknown[]) : [];
    return new Map(results.filter(isPublicPackageLookupEntry));
  } catch {
    return new Map();
  }
}
