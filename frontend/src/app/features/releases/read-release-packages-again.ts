/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { DestroyRef, Signal, inject, signal } from '@angular/core';
import type { ReleaseSummary } from '@core/models';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';

export function createReadReleasePackagesAgain(changed: (release: ReleaseSummary) => void): { starting: Signal<boolean>; start: (release: string) => void } {
  const sbom = inject(SbomApiService);
  const notify = inject(NotifyService);
  const destroyRef = inject(DestroyRef);
  const starting = signal(false);
  const start = (release: string) => {
    if (starting()) return;
    starting.set(true);
    sbom.collectRelease(release).subscribe({
      next: (answer) => {
        starting.set(false);
        if (!destroyRef.destroyed) changed(answer);
      },
      error: (error: unknown) => {
        starting.set(false);
        notify.failure('Failed to read the release again', error);
      },
    });
  };
  return { starting: starting.asReadonly(), start };
}
