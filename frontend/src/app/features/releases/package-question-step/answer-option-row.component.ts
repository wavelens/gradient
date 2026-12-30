/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, input, output } from '@angular/core';

@Component({
  selector: 'app-answer-option-row',
  template: `
    <label>
      <input type="radio" [name]="group()" [value]="value()" [checked]="selected()" (change)="choose.emit()" />
      <span class="texts">
        <span class="label">{{ label() }}</span>
        @if (explanation(); as text) {
          <span class="explanation">{{ text }}</span>
        }
      </span>
    </label>
    <div class="fields"><ng-content /></div>
  `,
  styleUrl: './answer-option-row.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
  host: { '[class.is-selected]': 'selected()' },
})
export class AnswerOptionRow {
  readonly group = input.required<string>();
  readonly value = input.required<string>();
  readonly label = input.required<string>();
  readonly explanation = input('');
  readonly selected = input(false, { transform: booleanAttribute });
  readonly choose = output<void>();
}
