/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, inject, input } from '@angular/core';
import { RouterLink } from '@angular/router';
import { LabelExplanationButtonComponent, MessageBannerComponent } from '@gradient/ui/ui';
import type { AccessState, TaskDetailsResponse } from '@core/models';
import { repositoryPath } from '@shared/evaluation';
import { links } from '@shared/routing';
import { AccessService } from './access.service';

export function disableFileTaskEditing(access: AccessState, definedInRepo: boolean): AccessState {
  return definedInRepo && !access.managed ? { ...access, canEdit: false, definedInRepo: true } : access;
}

type TaskSettingsPage = 'general' | 'triggers' | 'repository';

const EDITING_ADVICE: Record<TaskSettingsPage, string> = {
  general: 'Change the locked settings in that file. All other settings stay editable here.',
  triggers: 'Change the triggers in that file. You can edit only POST request triggers here.',
  repository: 'All tasks in this repository use one connection to a Git host.',
};

@Component({
  selector: 'app-task-repository-banner',
  standalone: true,
  imports: [LabelExplanationButtonComponent, MessageBannerComponent, RouterLink],
  template: `
    @if (fileTask(); as task) {
      <gr-message-banner type="info" data-testid="defined-in-repository">
        {{ task.active ? 'Defined in gradient.toml of' : 'No longer in gradient.toml of' }}
        <a class="repository" [routerLink]="repositoryLink()">{{ repositoryPath(task.repository) }}</a>
        @if (advice(); as text) {
          <gr-label-explanation-button iconButtonAriaLabel="About tasks from gradient.toml" [explanationText]="text" />
        }
      </gr-message-banner>
    }
  `,
  styles: `
    :host { display: contents; }
    .repository { overflow-wrap: anywhere; text-decoration: underline; }
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class TaskRepositoryBannerComponent {
  private readonly accessService = inject(AccessService);
  readonly projectUrlName = input.required<string>();
  readonly page = input.required<TaskSettingsPage>();
  readonly access = input.required<AccessState>();
  readonly task = input.required<Pick<TaskDetailsResponse, 'source_repository' | 'repository' | 'active'> | null | undefined>();

  protected readonly fileTask = computed(() => (this.task()?.source_repository ? this.task() : null));
  protected readonly repositoryPath = repositoryPath;
  protected readonly repositoryLink = computed(() => links.projectRepository(this.projectUrlName(), this.fileTask()?.source_repository ?? ''));
  private readonly writable = computed(() => this.accessService.isWritable(this.access()));
  protected readonly advice = computed(() => {
    const writable = this.writable();
    if (!this.fileTask()?.active) {
      return writable
        ? 'Members can delete this inactive task on the General page. The task can become active again with its return to the file.'
        : 'This inactive task can become active again with its return to the file.';
    }
    return writable ? EDITING_ADVICE[this.page()] : '';
  });
}
