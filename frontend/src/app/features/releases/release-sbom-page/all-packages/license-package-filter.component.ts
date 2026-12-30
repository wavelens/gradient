/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, input, model, output } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { ButtonComponent, TabSwitchComponent } from '@gradient/ui/ui';
import { SegmentedBarComponent } from '@shared/ui';
import type { LicenseBarPart } from './license-parts';

@Component({
  selector: 'app-license-package-filter',
  imports: [ButtonComponent, FormsModule, SegmentedBarComponent, TabSwitchComponent],
  template: `
    <header>
      <h2>Licenses</h2>
      <p>
        <span class="label">Product license</span> {{ productLicense() || 'Missing' }}
        @if (canEdit()) {
          <button grButton class="gr-button-padding-outside" type="button" text size="small" icon="edit" label="Change" aria-label="Change product license" (click)="licenseChangeRequested.emit()"></button>
        }
      </p>
    </header>
    @if (parts().length) {
      <gr-segmented-bar aria-hidden="true" [segments]="parts()" />
      <gr-tab-switch ariaLabel="Packages per license" optionColor="color" [options]="options()" [ngModel]="selected()" (ngModelChange)="selected.set($event)" />
    }
  `,
  styleUrl: './license-package-filter.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class LicensePackageFilter {
  readonly parts = input.required<readonly LicenseBarPart[]>();
  readonly productLicense = input<string | null>();
  readonly canEdit = input(false, { transform: booleanAttribute });
  readonly selected = model<string | null>(null);
  readonly licenseChangeRequested = output<void>();

  protected readonly options = computed(() => [
    { label: `All ${this.parts().reduce((sum, { packages }) => sum + packages, 0)}`, value: null },
    ...this.parts().map(({ label, packages, color }) => ({ label: `${label} ${packages}`, value: label, color })),
  ]);
}
