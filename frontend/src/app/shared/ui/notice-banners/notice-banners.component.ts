/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, effect, inject, input, signal } from '@angular/core';
import type { NoticeResponse, NoticeScopeRef, NoticeSeverity } from '@core/models';
import { NoticeService } from '@core/services/notice.service';
import { type BadgeSeverity, MessageBannerComponent, type MessageBannerType } from '@gradient/ui/ui';
import { ServerTimestampToLocalDateTimePipe } from '@shared/text';
import { NoticeMessageComponent } from './notice-message.component';


export const noticeLevelDisplay: Record<NoticeSeverity, { label: string; banner: MessageBannerType; icon: string; badge: BadgeSeverity }> = {
  info: { label: 'Info', banner: 'info', icon: 'info', badge: 'info' },
  warning: { label: 'Warning', banner: 'warning', icon: 'warning', badge: 'warning' },
  urgent: { label: 'Urgent', banner: 'error', icon: 'campaign', badge: 'danger' },
};

@Component({
  selector: 'app-notice-banners',
  standalone: true,
  imports: [MessageBannerComponent, NoticeMessageComponent, ServerTimestampToLocalDateTimePipe],
  template: `
    @if (notices().length) {
      <section class="notices" aria-label="Notices">
        @for (notice of notices(); track notice.id) {
          @let level = levels[notice.level];
          <gr-message-banner [type]="level.banner" [icon]="level.icon" [heading]="notice.title">
            <span class="sr-only">{{ level.label }} notice.</span>
            @if (notice.message) {
              <app-notice-message class="notice-message" [text]="notice.message" />
            }
            @if (notice.scope === 'server' && scope().kind !== 'server') {
              <span class="notice-meta">Notice for the whole server{{ notice.show_until ? ' · until ' + (notice.show_until | serverDate) : '' }}</span>
            } @else if (notice.show_until) {
              <span class="notice-meta">Until {{ notice.show_until | serverDate }}</span>
            }
          </gr-message-banner>
        }
      </section>
    }
  `,
  styles: `
    @use '@gradient/ui/styles/variables' as *;
    .notices { display: flex; flex-direction: column; gap: $spacing-sm; margin-bottom: $spacing-lg; }
    .notices gr-message-banner { display: block; border-radius: $border-radius-md; background: var(--gr-surface-raised); }
    .notices gr-message-banner ::ng-deep .message-banner { margin-bottom: 0; }
    .notice-meta { display: block; margin-top: $spacing-xs; color: var(--gr-text-secondary); font-size: $font-size-sm; }
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class NoticeBannersComponent {
  scope = input.required<NoticeScopeRef>();

  private service = inject(NoticeService);

  protected readonly notices = signal<NoticeResponse[]>([]);
  protected readonly levels = noticeLevelDisplay;

  constructor() {
    effect((onCleanup) => {
      const subscription = this.service.active(this.scope()).subscribe({
        next: (notices) => this.notices.set(notices),
        error: () => this.notices.set([]),
      });
      onCleanup(() => subscription.unsubscribe());
    });
  }
}
