/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { ManufacturerResponse, ProductResponse, ReleaseSummary } from '@core/models';
import { commitLabel } from '@shared/evaluation/commit';
import { isReadyReleaseWithUnknownPackage, storePathWithoutPackageText } from '@shared/releases';
import { plural } from '@shared/text';
import type { PackageUnknownOrMissingFilter } from '../all-packages/packages-missing-references';

export interface SbomPublishRow {
  label: string;
  text: string;
  isUnsigned?: boolean;
  allPackagesFilter?: PackageUnknownOrMissingFilter;
}

export interface SbomPublishInput {
  product: ProductResponse;
  release: ReleaseSummary;
  packageCount: number;
  unknownDependencyPackageCount: number;
  noCpeOrRegistryAddressPackageCount: number;
  openQuestions: number;
  manufacturer: ManufacturerResponse | null;
  gitHostName: string;
}

export function buildSbomPublishRows({ product, release, packageCount, unknownDependencyPackageCount, noCpeOrRegistryAddressPackageCount, openQuestions, manufacturer, gitHostName }: SbomPublishInput): SbomPublishRow[] {
  const { name, contact, signing_cache: cache } = manufacturer ?? {};
  const rows: SbomPublishRow[] = [
    { label: 'Build', text: [release.git_ref, commitLabel(release.commit)].filter(Boolean).join(', ') },
    { label: `SBOM ${(release.published?.document_version ?? 0) + 1}`, text: `CycloneDX and SPDX, ${plural(packageCount, 'package')}` },
  ];
  if (openQuestions) rows.push({ label: 'Missing', text: plural(openQuestions, 'open question') });
  else if (isReadyReleaseWithUnknownPackage(release.state)) rows.push({ label: 'Missing', text: storePathWithoutPackageText });
  if (unknownDependencyPackageCount) rows.push({ label: 'Dependencies', text: `Unknown for ${plural(unknownDependencyPackageCount, 'package')}`, allPackagesFilter: 'unknown_dependencies' });
  if (noCpeOrRegistryAddressPackageCount) rows.push({ label: 'CPE or registry', text: `Missing for ${plural(noCpeOrRegistryAddressPackageCount, 'package')}`, allPackagesFilter: 'no_cpe_or_registry_address' });
  if (name && contact) rows.push({ label: 'Manufacturer', text: `${name}, ${contact}` });
  rows.push(cache ? { label: 'Signature', text: `Signed by ${cache}` } : { label: 'Signature', text: 'Not signed', isUnsigned: true });
  const hiddenOrVisible = release.unlisted_reason ? `Hidden: ${release.unlisted_reason}` : 'Anyone with the link can download the files';
  rows.push({ label: 'Customer page', text: product.public_page ? hiddenOrVisible : 'Off' });
  if (!product.public_page || release.unlisted_reason) rows.push({ label: 'Published files', text: 'Everyone who can open the task can download them' });
  if (product.attach_to_git_host_release) {
    rows.push({ label: gitHostName, text: release.git_tag_name ? `Will be attached to release ${release.git_tag_name} if it exists` : 'Built without a tag, will not be attached' });
  }
  return rows;
}
