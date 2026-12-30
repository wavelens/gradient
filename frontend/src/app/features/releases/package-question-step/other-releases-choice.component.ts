/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, input, model } from '@angular/core';
import { FormsModule } from '@angular/forms';
import type { ReleaseSummary } from '@core/models';
import { CheckboxComponent } from '@gradient/ui/ui';
import { getReleaseHeading } from '@shared/releases';

@Component({
  selector: 'app-other-releases-choice',
  imports: [CheckboxComponent, FormsModule],
  template: `
    <details>
      <summary>Also for these releases</summary>
      <div>
        @for (release of releases(); track release.id) {
          <gr-checkbox [label]="getReleaseHeading(release)" [ngModel]="selected().includes(release.id)" [ngModelOptions]="{ standalone: true }"
                       (ngModelChange)="tick(release.id, $event)" />
        }
      </div>
    </details>
  `,
  styles: `
    div {
      display: grid;
      gap: 0.5rem;
      margin-top: 0.5rem;
    }
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class OtherReleasesChoiceComponent {
  readonly releases = input.required<ReleaseSummary[]>();
  readonly selected = model<string[]>([]);

  protected readonly getReleaseHeading = getReleaseHeading;

  protected tick(release: string, isTicked: boolean): void {
    const others = this.selected().filter((id) => id !== release);
    this.selected.set(isTicked ? [...others, release] : others);
  }
}
