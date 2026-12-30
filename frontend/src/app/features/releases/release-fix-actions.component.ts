/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, input, output } from '@angular/core';
import { RouterLink } from '@angular/router';
import type { ProductResponse, ReleaseSummary } from '@core/models';
import { ButtonComponent } from '@gradient/ui/ui';
import type { ReleaseStateAction } from '@shared/releases';
import { links } from '@shared/routing';
import { createReadReleasePackagesAgain } from './read-release-packages-again';
import { type ReleaseUserPermissions, listAllowedRowStateActions } from './release-state-actions';

@Component({
  selector: 'app-release-fix-actions',
  standalone: true,
  imports: [RouterLink, ButtonComponent],
  template: `
    @if (actions().has('add-trigger')) {
      <a grButton [text]="text()" size="small" [severity]="buttonStyle('add-trigger')" icon="add" label="Add trigger" [routerLink]="triggerLink()"></a>
    }
    @if (actions().has('use-another-build')) {
      <button grButton [text]="text()" size="small" [severity]="buttonStyle('use-another-build')" icon="swap_horiz" label="Use another build" (click)="useAnotherBuild.emit()"></button>
    }
    @if (actions().has('try-again')) {
      <button grButton [text]="text()" size="small" [severity]="buttonStyle('try-again')" icon="refresh" label="Try again" [loading]="reading.starting()" (click)="reading.start(release().id)"></button>
    }
  `,
  styles: `
    @use '@gradient/ui/styles/variables' as *;

    :host { display: contents; }

    @media (max-width: $breakpoint-md - 1px) {
      :host([text]) > :first-child { margin-inline-start: -$spacing-sm; }
    }
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ReleaseFixActionsComponent {
  project = input.required<string>();
  task = input.required<string>();
  product = input.required<ProductResponse>();
  release = input.required<ReleaseSummary>();
  access = input.required<ReleaseUserPermissions>();
  isPrimary = input(false, { transform: booleanAttribute });
  text = input(false, { transform: booleanAttribute });
  changed = output<ReleaseSummary>();
  useAnotherBuild = output<void>();

  protected reading = createReadReleasePackagesAgain((release) => this.changed.emit(release));
  protected actions = computed(() => new Set(listAllowedRowStateActions(this.release(), this.product(), this.access())));
  protected triggerLink = computed(() => {
    const { receives_git_host_events, next_release_branch } = this.product();
    const branches = next_release_branch ? [next_release_branch] : [];
    return receives_git_host_events
      ? links.taskTriggerCreate(this.project(), this.task(), 'reporter_push', { branches, tags: ['!*'] })
      : links.taskTriggerCreate(this.project(), this.task(), 'polling', { branches });
  });

  protected buttonStyle(action: ReleaseStateAction): 'primary' | 'secondary' {
    const [first] = this.actions();
    return this.text() || (this.isPrimary() && action === first) ? 'primary' : 'secondary';
  }
}
