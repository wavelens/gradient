/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { inject } from '@angular/core';
import type { ReleaseSummary, SbomFileFormat } from '@core/models';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { saveResponse } from '@shared/download';

export const sbomFileFormats: readonly { format: SbomFileFormat; label: string; extension: string }[] = [
  { format: 'cyclonedx', label: 'CycloneDX', extension: 'cdx.json' },
  { format: 'spdx', label: 'SPDX', extension: 'spdx.json' },
];

export function createDownloadReleaseSbom(): (release: Pick<ReleaseSummary, 'id' | 'version'>, format: SbomFileFormat, documentVersion: number | null) => void {
  const api = inject(SbomApiService);
  const notify = inject(NotifyService);
  return ({ id, version }, format, documentVersion) => {
    const { extension } = sbomFileFormats.find((known) => known.format === format)!;
    const file = documentVersion === null ? api.downloadReleaseSbomDraft(id, format) : api.downloadSbomFile(id, documentVersion, format);
    file.subscribe({
      next: (response) => saveResponse(response, `sbom-${version ?? 'next-release'}.${extension}`),
      error: (error: unknown) => notify.failure('Failed to download the SBOM', error),
    });
  };
}
