/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, input, output } from '@angular/core';
import { ButtonComponent } from '@gradient/ui/ui';
import { AccessState } from '@core/models/access.model';

@Component({
  selector: 'app-item-settings-button',
  standalone: true,
  imports: [ButtonComponent],
  host: { style: 'display: contents' },
  template: `
    @if (button(); as button) {
      <button
        grButton
        type="button"
        severity="secondary"
        [label]="button.label"
        [icon]="button.icon"
        [size]="size()"
        [attr.aria-label]="itemName() ? button.label + ' ' + itemName() : null"
        [loading]="loading()"
        [disabled]="disabled()"
        (click)="editOrViewClick.emit()"
      ></button>
    }
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ItemSettingsButtonComponent {
  access = input.required<AccessState | null | undefined>();
  itemName = input('');
  size = input<'small' | 'normal'>('normal');
  loading = input(false, { transform: booleanAttribute });
  disabled = input(false, { transform: booleanAttribute });
  editOrViewClick = output<void>();

  protected button = computed(() => {
    const state = this.access();
    if (state?.managed) return { label: 'View', icon: 'visibility' };
    if (state?.canEdit) return { label: 'Edit', icon: 'edit' };
    return null;
  });
}
