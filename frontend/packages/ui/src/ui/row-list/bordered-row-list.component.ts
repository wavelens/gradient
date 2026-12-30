/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, input } from '@angular/core';

/// All lists on the page share the same columns. The title is inside the card, so its menu button can align with the row menu buttons.
@Component({
  selector: 'gr-bordered-row-list',
  standalone: true,
  template: `
    <header class="bordered-row-list__header">
      <div class="bordered-row-list__heading">
        <h2>{{ title() }}</h2>
        <ng-content select="[slot=after-title]"></ng-content>
      </div>
      <div class="bordered-row-list__actions"><ng-content select="[slot=actions]"></ng-content></div>
    </header>
    @if (emptyText(); as text) { <p class="bordered-row-list__empty-text">{{ text }}</p> }
    <div class="bordered-row-list__rows" role="list" [attr.aria-label]="title()" [attr.aria-describedby]="columnHeadingsId()"><ng-content></ng-content></div>
    <div class="bordered-row-list__footer"><ng-content select="[slot=footer]"></ng-content></div>
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './bordered-row-list.component.scss',
  host: { '[attr.title]': 'null', '[class.has-shared-columns]': '!!columnHeadingsId()' },
})
export class BorderedRowListComponent {
  title = input.required<string>();
  emptyText = input<string>();
  columnHeadingsId = input<string>();
}
