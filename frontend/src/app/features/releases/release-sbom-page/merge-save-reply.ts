/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { OpenQuestion, ReleaseSbomResponse, SaveAnswersResponse } from '@core/models';
import { productPackageId } from './open-sbom-questions-by-kind';

export function applySbomSaveReply(page: ReleaseSbomResponse, reply: SaveAnswersResponse['sbom']): ReleaseSbomResponse {
  const { removed_packages: removed, all_packages_returned: isComplete, ...changed } = reply;
  if (changed.state.type !== 'ready') return { ...page, evaluation: changed.evaluation, change_key: changed.change_key, state: changed.state };
  if (isComplete) return changed;
  const packages = new Map(page.packages.map((row) => [row.id, row]));
  for (const id of removed) packages.delete(id);
  for (const row of changed.packages) packages.set(row.id, row);
  return { ...changed, packages: [...packages.values()].sort((a, b) => (a.id < b.id ? -1 : 1)) };
}

export function findSavedValueForClosedQuestion(page: ReleaseSbomResponse, { package: id, field }: OpenQuestion): string | null {
  if (id === productPackageId) return field === 'license' ? (page.product_license ?? null) : null;
  const row = page.packages.find((other) => other.id === id);
  if (field === 'license' || field === 'creator' || field === 'version') return row?.[field] ?? null;
  return null;
}
