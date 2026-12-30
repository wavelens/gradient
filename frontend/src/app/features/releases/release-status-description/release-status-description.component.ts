/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, input } from '@angular/core';
import { RouterLink } from '@angular/router';
import type { ProductResponse, ReleaseSummary } from '@core/models';
import { commitLabel } from '@shared/evaluation';
import type { ReleaseStateAction } from '@shared/releases';
import { links } from '@shared/routing';
import { type ReleaseUserPermissions, canUseStateAction, listReleaseStateNotes } from '../release-state-actions';

export function splitMessageIntoMonoParts(message: string, monoValues: readonly string[]): { text: string; mono: boolean }[] {
  if (!monoValues.length) return [{ text: message, mono: false }];
  const values = monoValues.map((value) => value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('|');
  return message.split(new RegExp(`(?<![\\w.-])(${values})(?![\\w-])`))
    .map((text, index) => ({ text, mono: index % 2 === 1 }))
    .filter(({ text }) => text);
}

@Component({
  selector: 'app-release-status-description',
  standalone: true,
  imports: [RouterLink],
  templateUrl: './release-status-description.component.html',
  styleUrl: './release-status-description.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ReleaseStatusDescriptionComponent {
  project = input.required<string>();
  task = input.required<string>();
  product = input.required<ProductResponse>();
  release = input.required<ReleaseSummary>();
  access = input.required<ReleaseUserPermissions>();

  protected readonly links = links;
  protected notes = computed(() => {
    const release = this.release();
    const commits = [release.commit, release.failed_newest_commit?.commit].filter((commit) => !!commit).map(commitLabel);
    const shown = new Set<ReleaseStateAction>();
    return listReleaseStateNotes(release, this.product()).filter(({ text }) => text).map((note) => {
      const first = note.actions.filter((action) => !shown.has(action));
      first.forEach((action) => shown.add(action));
      const text = [note.text, ...first.map((action) => this.nextStepSentenceForAction(action))].filter(Boolean).join(' ');
      return {
        text,
        parts: splitMessageIntoMonoParts(text, [...release.packages, ...commits]),
        actions: first.filter((action) => canUseStateAction(action, release, this.product(), this.access())),
      };
    });
  });

  private nextStepSentenceForAction(action: ReleaseStateAction): string | null {
    const { canEditProducts, triggers } = this.access();
    if (action === 'open-product-settings' && canEditProducts && this.product().managed) {
      return 'Change renamed packages in the configuration of this server.';
    }
    if (action !== 'add-trigger' || canUseStateAction(action, this.release(), this.product(), this.access())) return null;
    return triggers.managed && canEditProducts ? 'Add it to the configuration of this server.' : 'Ask someone who can manage triggers.';
  }
}
