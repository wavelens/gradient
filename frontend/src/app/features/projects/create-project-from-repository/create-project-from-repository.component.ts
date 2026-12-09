/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, inject, signal } from '@angular/core';
import { Router } from '@angular/router';
import { ButtonComponent, EmptyStateComponent, PageLayoutComponent } from '@gradient/ui/ui';
import { AddRepositoryComponent, CreateProjectDialogComponent, injectCanCreateProject } from '@shared/forms';
import { entityKindToIconName } from '@shared/ui';
import { links } from '@shared/routing';

@Component({
  selector: 'app-create-project-from-repository',
  standalone: true,
  imports: [PageLayoutComponent, ButtonComponent, EmptyStateComponent, AddRepositoryComponent, CreateProjectDialogComponent],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <gr-page-layout title="Create project" width="form"
      [subtitle]="canCreateProject() ? 'Paste the Git URL of a flake. Gradient can create a project with a task and a cache, then start the first build.' : undefined">
      @if (canCreateProject()) {
        <div class="create-project">
          <app-add-repository autoFocusUrlInput />
          <button grButton severity="secondary" [text]="true" label="Create empty project" icon="add" (click)="showCreateDialog.set(true)"></button>
        </div>
      } @else {
        <gr-empty-state [icon]="entityKindToIconName.project" title="No permission to create projects"
          message="Ask a project administrator to add this account to a project." />
      }
    </gr-page-layout>
    <app-create-project-dialog [(visible)]="showCreateDialog" (created)="openCreatedProject($event)" />
  `,
  styles: `
    @use '@gradient/ui/styles/variables' as *;

    .create-project { display: flex; flex-direction: column; align-items: flex-start; gap: $spacing-md; }
  `,
})
export class CreateProjectFromRepositoryComponent {
  protected readonly entityKindToIconName = entityKindToIconName;
  protected readonly canCreateProject = injectCanCreateProject();
  protected readonly showCreateDialog = signal(false);
  private router = inject(Router);

  protected openCreatedProject(name: string): void {
    void this.router.navigateByUrl(links.project(name));
  }
}
