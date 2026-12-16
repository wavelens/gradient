/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, InjectionToken, booleanAttribute, computed, inject, input, output, ChangeDetectionStrategy } from '@angular/core';
import { IconComponent } from '../icon/icon.component';
import { CommonModule } from '@angular/common';

export type MessageBannerType = 'error' | 'success' | 'info' | 'warning';

export const MESSAGE_BANNER_ROLE = new InjectionToken<'status' | 'alert' | null>('MESSAGE_BANNER_ROLE', {
  factory: () => 'status',
});

const DEFAULT_ICONS: Record<MessageBannerType, string> = {
  error: 'error',
  success: 'check_circle',
  info: 'info',
  warning: 'warning',
};

@Component({
  selector: 'gr-message-banner',
  standalone: true,
  imports: [IconComponent, CommonModule],
  templateUrl: './message-banner.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './message-banner.component.scss',
})
export class MessageBannerComponent {
  type = input<MessageBannerType>('info');
  icon = input<string>();
  heading = input<string>();
  compact = input(false, { transform: booleanAttribute });
  showCloseButton = input(false);
  closeButtonClicked = output<void>();
  private injectedMessageBannerRole = inject(MESSAGE_BANNER_ROLE);
  protected role = computed(() =>
    this.injectedMessageBannerRole && this.type() === 'error' ? 'alert' : this.injectedMessageBannerRole,
  );

  resolvedIcon = computed(() => this.icon() ?? DEFAULT_ICONS[this.type()]);
}
