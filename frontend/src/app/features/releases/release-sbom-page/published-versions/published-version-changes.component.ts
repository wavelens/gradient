/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, input } from '@angular/core';
import type { PackageVersion, PublishedSbomChanges } from '@core/models';
import { ListWithShowAll } from '../../list-with-show-all.component';
import { visibleRowCount } from '../visible-row-range';
import { describeReleaseChanges, groupPackagesByChange } from './sbom-changes-texts';

const packageCountBeforeShowAll = 8;

interface ChangeRow {
  names: readonly string[];
  texts: readonly string[];
}

const nameAndVersion = ({ name, version }: PackageVersion) => (version ? `${name} ${version}` : name);

function shortenNames(row: ChangeRow): ChangeRow {
  const visible = visibleRowCount(row.names.length, packageCountBeforeShowAll);
  return visible === row.names.length ? row : { ...row, names: [...row.names.slice(0, visible), `and ${row.names.length - visible} more`] };
}

@Component({
  selector: 'app-published-version-changes',
  imports: [ListWithShowAll],
  template: `
    @for (part of parts(); track part.title) {
      <h3>{{ part.title }}</h3>
      <app-list-with-show-all [label]="part.title" [rows]="part.rows" [shortRows]="part.shortRows" [count]="part.count" [more]="part.more">
        <ng-template let-row>
          {{ row.names.join(', ') }}
          @for (text of row.texts; track $index) {
            <span>{{ text }}</span>
          }
        </ng-template>
      </app-list-with-show-all>
    }
  `,
  styleUrl: './published-version-changes.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class PublishedVersionChanges {
  readonly changes = input.required<PublishedSbomChanges>();

  protected readonly parts = computed(() => {
    const changes = this.changes();
    const list = (title: string, names: readonly string[], count = names.length) => ({
      title, count, more: count - names.length, rows: names.map((name): ChangeRow => ({ names: [name], texts: [] })),
    });
    return [
      list('Release', describeReleaseChanges(changes)),
      list('Added packages', changes.added.map(nameAndVersion), changes.added_count),
      list('Removed packages', changes.removed.map(nameAndVersion), changes.removed_count),
      ...groupPackagesByChange(changes).map(({ title, packageCount, notListedPackageCount, rows }) => ({
        title: packageCount > 1 ? `${title} (${packageCount})` : title,
        count: packageCount,
        more: notListedPackageCount,
        rows: rows.map(({ packages, texts }): ChangeRow => ({ names: packages.map(nameAndVersion), texts })),
      })),
    ].filter(({ count }) => count > 0).map((part) => (
      { ...part, shortRows: part.rows.slice(0, visibleRowCount(part.rows.length, packageCountBeforeShowAll)).map(shortenNames) }
    ));
  });
}
