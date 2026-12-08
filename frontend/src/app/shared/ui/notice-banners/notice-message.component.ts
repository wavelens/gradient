/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, input } from '@angular/core';
import { splitTextIntoLinks } from '@shared/text';

@Component({
  selector: 'app-notice-message',
  standalone: true,
  template: `@for (part of parts(); track $index) {@if (part.href) {<a [href]="part.href" target="_blank" rel="noopener noreferrer">{{ part.text }}</a>} @else {<span>{{ part.text }}</span>}}`,
  styles: `:host { display: block; white-space: pre-line; overflow-wrap: anywhere; }`,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class NoticeMessageComponent {
  text = input.required<string>();

  protected readonly parts = computed(() => splitTextIntoLinks(this.text()));
}
