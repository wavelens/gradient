/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, input, model } from '@angular/core';
import { FormsModule } from '@angular/forms';
import type { AccessState } from '@core/models/access.model';
import { FormFieldComponent, InputDirective } from '@gradient/ui/ui';
import { MANAGED_ITEM_DISABLED_REASON, ManagedDisableDirective } from '@shared/access';

@Component({
  selector: 'app-own-license-form',
  imports: [FormFieldComponent, FormsModule, InputDirective, ManagedDisableDirective],
  template: `
    @if (needsCompany()) {
      <gr-form-field label="Company" for="own-license-company" [hint]="companyAccess()?.managed ? managedReason : 'Part of the license ID, saved for the whole project'">
        <input grInput id="own-license-company" autocomplete="organization" [appManagedDisable]="companyAccess()" [(ngModel)]="company" />
      </gr-form-field>
    }
    <gr-form-field label="Name of the license" for="own-license-name">
      <input grInput id="own-license-name" autocomplete="off" placeholder="Firmware license" [(ngModel)]="name" />
    </gr-form-field>
    <gr-form-field label="Text" for="own-license-text">
      <textarea grInput id="own-license-text" rows="6" [(ngModel)]="text"></textarea>
    </gr-form-field>
  `,
  styles: ':host { display: contents; }',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class OwnLicenseForm {
  readonly name = model('');
  readonly text = model('');
  readonly company = model('');
  readonly needsCompany = input(false, { transform: booleanAttribute });
  readonly companyAccess = input<AccessState | null>(null);
  protected readonly managedReason = MANAGED_ITEM_DISABLED_REASON;
}
