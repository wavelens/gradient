/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, input } from '@angular/core';
import { IconComponent } from '@gradient/ui/ui';
import { parseWildcardPatterns } from './wildcard';
import { splitSegments } from './wildcard-error';

@Component({
  selector: 'app-evaluation-wildcard',
  standalone: true,
  imports: [IconComponent],
  templateUrl: './evaluation-wildcard.component.html',
  styleUrl: './evaluation-wildcard.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class EvaluationWildcardComponent {
  wildcard = input.required<string>();

  protected patterns = computed(() =>
    parseWildcardPatterns(this.wildcard()).map(({ path, excluded }) => ({
      excluded,
      segments: splitSegments(path).map(({ text, quoted }) => ({ text, glob: !quoted && text.includes('*') })),
    })),
  );
}
