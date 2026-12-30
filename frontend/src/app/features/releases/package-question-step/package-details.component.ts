/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, input } from '@angular/core';
import type { SbomPackageDetails } from '@core/models';
import { CopyFieldComponent, ScrollRegionDirective, mediaQuerySignal } from '@gradient/ui/ui';
import { plural, toDisplayFilePaths } from '@shared/text';

const shownFileCount = 50;

@Component({
  selector: 'app-package-details',
  imports: [CopyFieldComponent, ScrollRegionDirective],
  template: `
    <details [open]="!isNarrowScreen()">
      <summary>More about this package</summary>
      <dl>
        @if (details().version; as version) {
          <div><dt>Version</dt><dd>{{ version.value }}</dd></div>
        }
        @if (details().declared_license; as declared) {
          <div><dt>License it states itself</dt><dd>{{ declared }}</dd></div>
        }
        @if (details().source_url; as source) {
          <div><dt>Source</dt><dd><gr-copy-field [value]="source" label="Source" /></dd></div>
        }
        @for (path of details().store_paths; track path) {
          <div><dt>Store path</dt><dd><gr-copy-field [value]="path" label="Store path" /></dd></div>
        }
        @if (details().file_count) {
          <div>
            <dt>{{ fileCount() }}</dt>
            <dd>
              <ul grScrollRegion class="gr-scroll-fade-column">
                @for (path of shownFiles(); track $index) {
                  <li>{{ path }}</li>
                }
                @if (details().file_count > shownFiles().length) {
                  <li>{{ details().file_count - shownFiles().length }} more</li>
                }
              </ul>
            </dd>
          </div>
        }
      </dl>
    </details>
  `,
  styleUrl: './package-details.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class PackageDetails {
  readonly details = input.required<SbomPackageDetails>();

  protected readonly isNarrowScreen = mediaQuerySignal('(max-width: 767px)');
  protected readonly shownFiles = computed(() => toDisplayFilePaths(this.details().files.map(({ path }) => path)).slice(0, shownFileCount));
  protected readonly fileCount = computed(() => plural(this.details().file_count, 'file'));
}
