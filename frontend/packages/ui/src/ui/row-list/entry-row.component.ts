/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { NgTemplateOutlet } from '@angular/common';
import { ChangeDetectionStrategy, Component, booleanAttribute, input } from '@angular/core';
import { RouterLink, type UrlTree } from '@angular/router';

@Component({
  selector: 'gr-entry-row',
  standalone: true,
  imports: [NgTemplateOutlet, RouterLink],
  templateUrl: './entry-row.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './entry-row.component.scss',
  host: { role: 'listitem', '[class.is-link]': '!!link()', '[class.is-done]': 'isDone()', '[class.is-branch-entry]': 'isBranchEntry()' },
})
export class EntryRowComponent {
  link = input<unknown[] | string | UrlTree>();
  isDone = input(false, { transform: booleanAttribute });
  isBranchEntry = input(false, { transform: booleanAttribute });
}
