/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, inject } from '@angular/core';
import { ConfigService } from '@core/services/config.service';

@Component({
  selector: 'app-terms-acceptance-notice',
  standalone: true,
  templateUrl: './terms-acceptance-notice.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styles: `
    p {
      margin: var(--gr-space-md, 1rem) 0 0;
      text-align: center;
      color: var(--gr-text-secondary);
      font-size: 0.875rem;
    }

    a {
      color: var(--gr-text-primary);
      text-decoration: underline;
    }
  `,
})
export class TermsAcceptanceNoticeComponent {
  protected readonly config = inject(ConfigService);
}
