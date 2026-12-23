/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, input, output } from '@angular/core';
import { ButtonComponent, MessageBannerComponent } from '@gradient/ui/ui';

@Component({
  selector: 'gr-updates-stopped-warning',
  standalone: true,
  imports: [ButtonComponent, MessageBannerComponent],
  template: `
    <gr-message-banner compact type="warning">
      Updates stopped. {{ reason() }}
      <button grButton label="Retry" size="small" severity="secondary" (click)="retry.emit()"></button>
    </gr-message-banner>
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class UpdatesStoppedWarningComponent {
  reason = input.required<string>();
  retry = output<void>();
}
