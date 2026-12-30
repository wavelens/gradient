/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, input } from '@angular/core';
import type { ReleaseSbomResponse } from '@core/models';
import { SegmentedBarComponent, ratioSegments } from '@shared/ui';

@Component({
  selector: 'app-release-sbom-progress-bars',
  imports: [SegmentedBarComponent],
  template: `
    <ul>
      @for (row of rows(); track row.label) {
        <li>
          <div>
            <span class="label">{{ row.label }}<span class="phone-sr-only">{{ row.endOfLabel }}</span></span>
            <span>{{ row.done }} of {{ row.total }}</span>
          </div>
          <gr-segmented-bar aria-hidden="true" [segments]="row.segments" />
        </li>
      }
    </ul>
  `,
  styleUrl: './release-sbom-progress-bars.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ReleaseSbomProgressBars {
  readonly totals = input.required<ReleaseSbomResponse['totals']>();

  protected readonly rows = computed(() => {
    const { licenses, creators, contents } = this.totals();
    return [
      { label: 'Licenses', endOfLabel: '', ...licenses },
      { label: 'Creators', endOfLabel: '', ...creators },
      { label: 'Lock files', endOfLabel: ' and binaries', ...contents },
    ].map((row) => ({ ...row, segments: ratioSegments(row.done, row.total, 'completed').slice(0, 1) }));
  });
}
