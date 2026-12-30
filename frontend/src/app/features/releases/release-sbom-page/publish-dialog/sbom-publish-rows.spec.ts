/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { ManufacturerResponse, ProductResponse, ReleaseSummary } from '@core/models';
import { buildProduct, buildReleaseSummary } from '@shared/releases/release.testing';
import { buildSbomPublishRows } from './sbom-publish-rows';

const manufacturer: ManufacturerResponse = { name: 'Acme GmbH', contact: 'https://acme.example', signing_cache: 'acme-releases', managed: false };

function rows(product: Partial<ProductResponse> = {}, release: Partial<ReleaseSummary> = {}, openQuestions = 0, known = manufacturer, unknownDependencyPackageCount = 0, noCpeOrRegistryAddressPackageCount = 0) {
  const list = buildSbomPublishRows({ product: buildProduct(product), release: buildReleaseSummary(release), packageCount: 230, unknownDependencyPackageCount, noCpeOrRegistryAddressPackageCount, openQuestions, manufacturer: known, gitHostName: 'GitHub' });
  return Object.fromEntries(list.map(({ label, text }) => [label, text]));
}

describe('buildSbomPublishRows', () => {
  it('names everything that gets public', () => {
    expect(rows({ public_page: true })).toEqual({
      Build: 'v2.4.0, 3f9c1aa',
      'SBOM 1': 'CycloneDX and SPDX, 230 packages',
      Manufacturer: 'Acme GmbH, https://acme.example',
      Signature: 'Signed by acme-releases',
      'Customer page': 'Anyone with the link can download the files',
      GitHub: 'Will be attached to release v2.4.0 if it exists',
    });
  });

  it('counts the next number and open questions', () => {
    expect(rows({}, { published: { document_version: 2, published_at: '2026-12-12T10:00:00', open_questions: 0 } }, 3)).toMatchObject({ 'SBOM 3': 'CycloneDX and SPDX, 230 packages', Missing: '3 open questions' });
  });

  it('counts packages with unknown dependencies', () => {
    expect(rows({}, {}, 0, manufacturer, 63)).toMatchObject({ Dependencies: 'Unknown for 63 packages' });
  });

  it('counts packages without CPE and registry address', () => {
    expect(rows({}, {}, 0, manufacturer, 0, 12)).toMatchObject({ 'CPE or registry': 'Missing for 12 packages' });
    expect(rows()).not.toHaveProperty('CPE or registry');
  });

  it('a release without a tag says it is not attached', () => {
    expect(rows({}, { git_tag_name: null })).toMatchObject({ GitHub: 'Built without a tag, will not be attached' });
    expect(rows({ attach_to_git_host_release: false })).not.toHaveProperty('GitHub');
  });

  it('names a hidden release, a customer page that is off and a missing signature', () => {
    expect(rows({ public_page: true }, { unlisted_reason: 'Replaced by 2.4.1' })).toMatchObject({ 'Customer page': 'Hidden: Replaced by 2.4.1', 'Published files': 'Everyone who can open the task can download them' });
    expect(rows({}, {}, 0, { ...manufacturer, signing_cache: null })).toMatchObject({ 'Customer page': 'Off', 'Published files': 'Everyone who can open the task can download them', Signature: 'Not signed' });
  });
});
