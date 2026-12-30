/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { ChangedPackage, PackagesWithChange, PublishedSbom, PublishedSbomChanges } from '@core/models';
import { buildProduct, buildReleaseSummary } from '@shared/releases/release.testing';
import { buildPublishedSbomVersion } from '../sbom-page.testing';
import { getAttachmentStatusTextAndLink } from './attachment-status';
import { describeReleaseChanges, formatChangeCounts, groupPackagesByChange } from './sbom-changes-texts';

const none: PublishedSbomChanges = { added: [], added_count: 0, removed: [], removed_count: 0, changed: [], changed_count: 0, packages_by_change: [], license_texts_changed: false };

const count = (field: PackagesWithChange['field'], change: PackagesWithChange['change'], packages = 1): PackagesWithChange => ({ field, change, count: packages });

describe('getAttachmentStatusTextAndLink', () => {
  const status = (fields: Partial<PublishedSbom>, tag: string | null = 'v2.4.0', attaches = true) =>
    getAttachmentStatusTextAndLink(
      buildPublishedSbomVersion({ attachment_url: null, ...fields }), buildReleaseSummary({ git_ref: 'main', git_tag_name: tag }), buildProduct({ attach_to_git_host_release: attaches }), 'GitHub',
    );

  it.each<[string, boolean, Partial<PublishedSbom>]>([
    ['Attached to release v2.4.0 on GitHub', false, { attachment_status: 'Attached' }],
    ['No release for v2.4.0 on GitHub yet', true, { attachment_status: 'NoRelease' }],
    ['Not attached: Resource not accessible', true, { attachment_status: 'Failed', attachment_message: 'Resource not accessible' }],
    ['Waiting for GitHub', false, { attachment_status: 'Waiting' }],
  ])('%s', (text, canTryAgain, fields) => {
    expect(status(fields)).toEqual({ text, url: null, canTryAgain });
  });

  it('a release without a tag says it is not attached', () => {
    expect(status({ attachment_status: null }, null)?.text).toBe('Built without a tag, not attached');
    expect(status({ attachment_status: null }, null, false)).toBeNull();
    expect(status({ attachment_status: null })).toBeNull();
  });
});

describe('changes of a published version', () => {
  it('counts packages', () => {
    expect(formatChangeCounts({ ...none, added_count: 2, changed_count: 240 })).toBe('2 added, 240 changed');
    expect(formatChangeCounts(none)).toBe('No changed packages');
    expect(formatChangeCounts({ ...none, exchange_reason: { before: null, after: 'Update of ring' }, license_texts_changed: true })).toBe('Another build: Update of ring, License texts');
  });

  it('names every changed value of a package with the old and the new value', () => {
    const ring: ChangedPackage = {
      name: 'ring', version: '0.17.8',
      values: [
        { field: 'version', before: '0.17.7', after: '0.17.8' },
        { field: 'license', before: 'MIT', after: null },
        { field: 'cpe', before: null, after: 'cpe:2.3:a:ring:ring' },
        { field: 'delivery', before: 'delivered', after: 'build_only' },
      ],
      files: { added: 2, removed: 0, changed: 1 },
      dependencies: { added: ['cc', 'libc'], added_count: 2, removed: ['a', 'b', 'c', 'd', 'e'], removed_count: 7 },
    };
    const groups = groupPackagesByChange({
      ...none, changed: [ring], changed_count: 1,
      packages_by_change: [count('version', 'changed'), count('license', 'removed'), count('cpe', 'added'), count('delivery', 'changed'), count('dependencies', 'changed'), count('files', 'changed')],
    });
    expect(groups.map(({ title, rows }) => [title, ...rows.flatMap(({ texts }) => texts)])).toEqual([
      ['Changed version', '0.17.7, now 0.17.8'],
      ['Removed license', 'MIT'],
      ['New CPE', 'cpe:2.3:a:ring:ring'],
      ['Changed delivery', 'Delivered, now Needed only for the build'],
      ['Changed dependencies', 'Added: cc, libc', 'Removed: a, b, c, d, e and 2 more'],
      ['Changed files', '2 added, 1 changed'],
    ]);
  });

  it('puts packages with the same change into one group and those with equal values into one row', () => {
    const changed = (name: string, before: string | null, after: string): ChangedPackage => ({ name, values: [{ field: 'license', before, after }] });
    const groups = groupPackagesByChange({
      ...none, changed: [changed('ring', 'MIT', 'ISC'), changed('curl', null, 'curl'), changed('zlib', 'MIT', 'ISC'), changed('jq', 'MIT', 'Zlib')], changed_count: 4,
      packages_by_change: [count('license', 'added'), count('license', 'changed', 3)],
    });
    expect(groups.map(({ title, packageCount, rows }) => [title, packageCount, rows.map(({ packages, texts }) => [packages.map(({ name }) => name).join(), ...texts])])).toEqual([
      ['New license', 1, [['curl', 'curl']]],
      ['Changed license', 3, [['ring,zlib', 'MIT, now ISC'], ['jq', 'MIT, now Zlib']]],
    ]);
  });

  it('counts the packages that are not in the list', () => {
    const groups = groupPackagesByChange({
      ...none, changed: [{ name: 'ring', values: [{ field: 'cpe', before: null, after: 'cpe:2.3:a:ring:ring' }] }], changed_count: 500,
      packages_by_change: [count('license', 'removed', 2), count('cpe', 'added', 312)],
    });
    expect(groups.map(({ title, packageCount, notListedPackageCount }) => [title, packageCount, notListedPackageCount])).toEqual([['Removed license', 2, 2], ['New CPE', 312, 311]]);
  });

  it('names manufacturer, contact, license texts and the reason of another build', () => {
    expect(describeReleaseChanges({ ...none, manufacturer: { before: 'Acme', after: 'Acme GmbH' }, exchange_reason: { before: null, after: 'Security update' }, license_texts_changed: true }))
      .toEqual(['Another build: Security update', 'Manufacturer: Acme, now Acme GmbH', 'License texts']);
  });
});
