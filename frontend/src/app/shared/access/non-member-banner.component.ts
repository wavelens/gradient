/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, inject, input } from '@angular/core';
import { MessageBannerComponent } from '@gradient/ui/ui';
import { AuthService } from '@core/services/auth.service';

@Component({
  selector: 'app-non-member-banner',
  standalone: true,
  imports: [MessageBannerComponent],
  template: `
    @if (visible()) {
      <gr-message-banner type="info" icon="visibility">
        You are not a member of this private {{ kind() }}. Superusers can view every project and cache.
      </gr-message-banner>
    }
  `,
  styles: ':host { display: contents; }',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class NonMemberBannerComponent {
  private auth = inject(AuthService);
  readonly kind = input.required<'project' | 'cache'>();
  readonly isPublic = input.required<boolean>();
  readonly isMember = input.required<boolean>();
  protected readonly visible = computed(() => !this.isPublic() && !this.isMember() && this.auth.user()?.superuser === true);
}
