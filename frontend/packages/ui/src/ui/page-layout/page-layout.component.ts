/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, booleanAttribute, input, output, ChangeDetectionStrategy } from '@angular/core';
import { BreadcrumbComponent, type Crumb } from '../breadcrumb/breadcrumb.component';
import { ButtonComponent } from '../button/button.component';

export type PageWidth = 'form' | 'settings' | 'detail' | 'full';

@Component({
  selector: 'gr-page-layout',
  standalone: true,
  imports: [BreadcrumbComponent, ButtonComponent],
  templateUrl: './page-layout.component.html',
  host: { '[attr.title]': 'null' },
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './page-layout.component.scss',
})
export class PageLayoutComponent {
  breadcrumb = input<Crumb[]>([]);
  title = input.required<string>();
  /// Text shown after the title without truncation (a version, for example). The title takes two lines at most, then it ends with an ellipsis.
  titleSuffix = input<string>();
  subtitle = input<string>();
  /// Content widths of page types are `form` for creation flows, `settings` for all settings pages, `detail` for overviews and lists, and `full` for graphs and logs.
  width = input<PageWidth>('detail');
  /// Below 768 px the header shows only a button with this text and the title in one line.
  phoneBackLabel = input<string>();
  phoneBackDisabled = input(false, { transform: booleanAttribute });
  phoneBack = output<void>();
}
