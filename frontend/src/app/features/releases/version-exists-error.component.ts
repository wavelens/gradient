/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, input, output } from '@angular/core';
import { RouterLink, UrlTree } from '@angular/router';

export interface ExistingRelease {
  version: string;
  link: UrlTree;
}

@Component({
  selector: 'app-version-exists-error',
  standalone: true,
  imports: [RouterLink],
  template: `
    <p role="alert">
      {{ release().version }} exists already.
      <a [routerLink]="release().link" (click)="opened.emit()">Open {{ release().version }}</a>
    </p>
  `,
  styles: `
    @use '@gradient/ui/styles/variables' as *;

    p {
      margin: $spacing-xs 0 0;
      color: var(--gr-status-danger-text);
      font-size: $font-size-sm;
      overflow-wrap: anywhere;
    }
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class VersionExistsErrorComponent {
  release = input.required<ExistingRelease>();
  opened = output<void>();
}
