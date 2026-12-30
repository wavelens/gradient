/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, signal } from '@angular/core';
import type { KnownLicenses } from './license-expression-parser';

@Injectable({ providedIn: 'root' })
export class LicenseListsLoader {
  readonly lists = signal<Pick<KnownLicenses, 'licenses' | 'exceptions' | 'scancode'> | null>(null);
  readonly loading = signal(false);
  readonly failed = signal(false);

  load(): void {
    if (this.loading() || this.lists()) return;
    this.loading.set(true);
    this.failed.set(false);
    Promise.all([import('./spdx-licenses.json'), import('./scancode-licenses.json')])
      .then(
        ([spdx, scancode]) => this.lists.set({ ...spdx.default, scancode: scancode.default }),
        () => this.failed.set(true),
      )
      .finally(() => this.loading.set(false));
  }
}
