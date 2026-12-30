/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { EMPTY, Observable, expand, map } from 'rxjs';
import type { ProductReleasesResponse, ProductResponse, ReleaseSummary } from '@core/models';

export const releasesPerStep = 10;

export interface OlderReleaseRows {
  releases: ReleaseSummary[];
  shown: number;
  more: boolean;
}

function newestReleases(product: ProductResponse): ReleaseSummary[] {
  return product.releases.filter(({ version }) => version).slice(0, releasesPerStep);
}

export function orderedProductReleases(product: ProductResponse, older: OlderReleaseRows | undefined): ReleaseSummary[] {
  const inOrder = [
    ...product.releases.filter(({ version }) => !version),
    ...newestReleases(product),
    ...(older?.releases.slice(0, older.shown) ?? []),
    ...product.releases,
  ];
  return [...new Map(inOrder.map((release) => [release.id, release])).values()];
}

export function mergeOlderReleases(
  products: readonly ProductResponse[],
  known: ReadonlyMap<string, OlderReleaseRows>,
  reloaded: ReadonlyMap<string, OlderReleaseRows>,
): Map<string, OlderReleaseRows> {
  return new Map(products.flatMap(({ id }) => {
    const [before, after] = [known.get(id), reloaded.get(id)];
    const rows = after && (!before || after.shown >= before.shown) ? after : before;
    return rows ? [[id, rows]] : [];
  }));
}

export function fetchOlderReleases(
  product: ProductResponse,
  wanted: number,
  fetchPage: (before: string) => Observable<ProductReleasesResponse>,
): Observable<OlderReleaseRows> {
  const newest = newestReleases(product).at(-1);
  if (!newest) return EMPTY;
  const load = (before: string, loaded: ReleaseSummary[]) => fetchPage(before).pipe(
    map(({ releases, more_releases }): OlderReleaseRows => ({
      releases: [...loaded, ...releases],
      shown: wanted,
      more: more_releases && releases.length > 0,
    })),
  );
  return load(newest.id, []).pipe(
    expand(({ releases, more }) => (more && releases.length < wanted ? load(releases.at(-1)!.id, releases) : EMPTY)),
  );
}
