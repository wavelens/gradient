/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, input } from '@angular/core';
import type { OpenQuestion } from '@core/models';
import { plural, toDisplayFilePaths } from '@shared/text';
import { ListWithShowAll } from '../list-with-show-all.component';
import { visibleRowCount } from '../release-sbom-page/visible-row-range';

const pathCountBeforeShowAll = 5;

@Component({
  selector: 'app-remaining-source-files',
  imports: [ListWithShowAll],
  template: `
    @for (list of lists(); track list.paths) {
      <p>{{ list.title }}</p>
      @if (list.paths.length) {
        <app-list-with-show-all [label]="list.label" [rows]="list.paths" [shortRows]="list.firstPaths" [count]="list.count" [more]="list.count - list.paths.length">
          <ng-template let-path>{{ path }}</ng-template>
        </app-list-with-show-all>
      }
    }
  `,
  styleUrl: './remaining-source-files.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class RemainingSourceFiles {
  readonly files = input.required<Extract<OpenQuestion['kind'], { type: 'remaining_source_folder_files' }>>();

  protected readonly lists = computed(() => {
    const { lock_files, lock_file_paths, programs, program_paths } = this.files();
    return [
      { noun: 'lock file', label: 'Lock files', count: lock_files, storedPaths: lock_file_paths },
      { noun: 'program', label: 'Programs', count: programs, storedPaths: program_paths },
    ].filter(({ count }) => count).map(({ noun, label, count, storedPaths }) => {
      const paths = toDisplayFilePaths(storedPaths);
      return {
        label, count, paths,
        title: `${plural(count, `more ${noun}`)}, without ${count === 1 ? 'its' : 'their'} own question`,
        firstPaths: paths.slice(0, visibleRowCount(paths.length, pathCountBeforeShowAll)),
      };
    });
  });
}
