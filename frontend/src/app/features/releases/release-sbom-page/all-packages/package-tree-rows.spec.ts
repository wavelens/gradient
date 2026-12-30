/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { findPackageParents } from '@features/evaluations/dependency-tree/dependency-tree-rows';
import type { PackageRow } from '@core/models';
import { buildPackageRow } from '../sbom-page.testing';
import { buildVisibleTreeRows, searchPackages, shortenPath } from './package-tree-rows';

const packages = [
  buildPackageRow('gateway@2.4.0', { depends_on: ['openssl@3.4.0', 'curl@8.11.0', 'network@1', 'postgres@16'] }),
  buildPackageRow('curl@8.11.0', { depends_on: ['openssl@3.4.0'], license: 'curl', creator: 'Daniel Stenberg' }),
  buildPackageRow('network@1', { from_product_settings: true }),
  buildPackageRow('openssl@3.4.0', { depends_on: ['curl@8.11.0'], license: 'Apache-2.0' }),
  buildPackageRow('postgres@16', { delivered: false }),
].sort((a, b) => a.name.localeCompare(b.name));

function listRows(opened: string[], rows: PackageRow[] = packages) {
  const dependencies = new Map(rows.map(({ id, depends_on }) => [id, depends_on]));
  const parents = findPackageParents(['gateway@2.4.0'], (id) => dependencies.get(id) ?? []);
  const tree = buildVisibleTreeRows({ sortedPackages: rows, roots: ['gateway@2.4.0'], parents, openKeys: new Set(opened) });
  return tree.map(({ depth, heading, childCount }) => `${'  '.repeat(depth)}${heading} ${childCount}`);
}

describe('buildVisibleTreeRows', () => {
  it('shows the group Built from your configuration and the software that is not delivered on their own', () => {
    expect(listRows([])).toEqual(['gateway 2', 'Built from your configuration 1', 'Needed, but not delivered 1']);
    expect(listRows(['Built from your configuration'])).toContain('  network 0');
  });

  it('opens a package by name and stops at a circle', () => {
    expect(listRows(['/gateway@2.4.0', '/gateway@2.4.0/curl@8.11.0'])).toEqual([
      'gateway 2', '  curl 1', '    openssl 0', '  openssl 1', 'Built from your configuration 1', 'Needed, but not delivered 1',
    ]);
  });

  it('lists a package without a path at the top', () => {
    expect(listRows([], [...packages, buildPackageRow('zlib@1.3')])).toContain('zlib 0');
  });
});

describe('searchPackages', () => {
  it('searches name, version, license and creator', () => {
    const find = (text: string) => searchPackages(packages, text).map(({ name }) => name);
    expect(find('CURL')).toEqual(['curl']);
    expect(find('apache')).toEqual(['openssl']);
    expect(find('daniel curl')).toEqual(['curl']);
    expect(find('daniel ssl')).toEqual([]);
  });
});

describe('shortenPath', () => {
  it('names the first and the last package', () => {
    expect(shortenPath(['gateway', 'config-service', 'rustls', 'ring'])).toBe('gateway › … 2 more … › ring');
    expect(shortenPath(['gateway', 'curl', 'openssl'])).toBe('gateway › curl › openssl');
  });
});
