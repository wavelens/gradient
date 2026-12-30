/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, input } from '@angular/core';
import { RouterLink } from '@angular/router';
import type { TagBuildsResponse } from '@core/models';
import { ButtonComponent, MessageBannerComponent } from '@gradient/ui/ui';
import { links } from '@shared/routing';
import type { TaskTriggerAccess } from './tag-builds';

@Component({
  selector: 'app-no-tag-trigger-warning',
  standalone: true,
  imports: [RouterLink, ButtonComponent, MessageBannerComponent],
  template: `
    @if (warning(); as shown) {
      <gr-message-banner type="warning" role="status">
        {{ shown.text }}
        @if (shown.link; as link) {
          <a slot="action" grButton size="small" severity="secondary" target="_blank" [icon]="link.icon" [label]="link.label" [routerLink]="link.url"></a>
        }
      </gr-message-banner>
    }
  `,
  styles: ':host { display: block; }',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class NoTagTriggerWarningComponent {
  project = input.required<string>();
  task = input.required<string>();
  patterns = input.required<readonly string[]>();
  tagBuilds = input.required<Pick<TagBuildsResponse, 'builds_tags' | 'receives_git_host_events'> | null | undefined>();
  access = input.required<TaskTriggerAccess>();

  protected warning = computed(() => {
    const builds = this.tagBuilds();
    if (!builds || !this.patterns().length) return null;
    if (!builds.receives_git_host_events) {
      const { canEditTask, managed } = this.access();
      if (managed) return { text: 'Tags need a connection to the Git host. Add it to the configuration of this server.' };
      if (!canEditTask) return { text: 'Tags need a connection to the Git host. Ask someone who can edit this task.' };
      const url = links.taskPage(this.project(), this.task(), 'repository');
      return { text: 'Tags need a connection to the Git host.', link: { icon: 'settings', label: 'Repository', url } };
    }
    if (builds.builds_tags) return null;
    if (this.access().managed) return { text: 'No trigger builds tags yet. Add it to the configuration of this server.' };
    if (!this.access().canManageTriggers) return { text: 'No trigger builds tags yet. Ask someone who can manage triggers.' };
    const url = links.taskTriggerCreate(this.project(), this.task(), 'reporter_push', { branches: ['!*'], tags: this.patterns() });
    return { text: 'No trigger builds tags yet.', link: { icon: 'add', label: 'Add trigger', url } };
  });
}
