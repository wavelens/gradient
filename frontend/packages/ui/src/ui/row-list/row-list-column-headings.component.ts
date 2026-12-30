/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, input } from '@angular/core';

export interface ColumnHeadings {
  name: string;
  source: string;
  status: string;
  details?: string;
}

@Component({
  selector: 'gr-row-list-column-headings',
  standalone: true,
  template: `
    <div class="row-list-column-headings">
      <span>{{ headings().name }}</span>
      <span>{{ headings().source }}</span>
      <span>{{ headings().status }}</span>
      @if (headings().details; as details) { <span>{{ details }}</span> }
    </div>
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
  styleUrl: './row-list-column-headings.component.scss',
})
export class RowListColumnHeadingsComponent {
  headings = input.required<ColumnHeadings>();
}
