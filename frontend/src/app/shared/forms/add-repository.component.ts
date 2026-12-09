/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, ElementRef, afterNextRender, booleanAttribute, inject, input, signal, viewChild } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Router, RouterLink } from '@angular/router';
import { Observable, catchError, map, of, switchMap } from 'rxjs';
import { ButtonComponent, FormFieldComponent, InputDirective } from '@gradient/ui/ui';
import { ProjectsService } from '@core/services/projects.service';
import { TasksService } from '@core/services/tasks.service';
import { NotifyService } from '@core/services/notify.service';
import { apiErrorMessage } from '@core/services/api.service';
import { links } from '@shared/routing';
import { repositoryUrlError } from '@shared/text';

export const DEFAULT_WILDCARD = 'packages.x86_64-linux.**,checks.x86_64-linux.*';

interface CreatedTask {
  project: string;
  task: string;
}

@Component({
  selector: 'app-add-repository',
  standalone: true,
  imports: [FormsModule, RouterLink, ButtonComponent, FormFieldComponent, InputDirective],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <form class="add-repository" (ngSubmit)="submit()" novalidate>
      <gr-form-field label="Repository URL" for="add-repository-url" [invalid]="!!error()" [error]="error() ?? ''">
        <div class="add-repository__row">
          <input #urlInput grInput id="add-repository-url" name="repository" type="text" autocomplete="off" spellcheck="false"
            placeholder="https://github.com/you/repo" [ngModel]="url()" (ngModelChange)="urlChanged($event)" [disabled]="adding()" />
          <button grButton type="submit" label="Build" icon="play_arrow" [loading]="adding()" [disabled]="adding()"></button>
        </div>
      </gr-form-field>
      @if (projectName(); as project) {
        <a class="add-repository__options" [routerLink]="links.connectRepositoryTaskCreate(project, url().trim())"
          data-testid="add-repository-more-options">More options</a>
      }
    </form>
  `,
  styleUrl: './add-repository.component.scss',
})
export class AddRepositoryComponent {
  protected readonly links = links;
  private projects = inject(ProjectsService);
  private tasks = inject(TasksService);
  private notify = inject(NotifyService);
  private router = inject(Router);
  private urlInput = viewChild.required<ElementRef<HTMLInputElement>>('urlInput');

  readonly projectName = input<string | null>(null);
  readonly autoFocusUrlInput = input(false, { transform: booleanAttribute });

  protected url = signal('');
  protected error = signal<string | null>(null);
  protected adding = signal(false);

  constructor() {
    afterNextRender(() => {
      if (this.autoFocusUrlInput()) this.urlInput().nativeElement.focus();
    });
  }

  protected urlChanged(url: string): void {
    this.url.set(url);
    this.error.set(null);
  }

  protected submit(): void {
    if (this.adding()) return;
    const url = this.url().trim();
    const invalid = url ? repositoryUrlError(url) : 'Enter the repository URL.';
    if (invalid) {
      this.error.set(invalid);
      this.urlInput().nativeElement.focus();
      return;
    }
    this.adding.set(true);
    this.error.set(null);
    const project = this.projectName();
    (project ? this.createTaskAndStartEvaluation(project, url) : this.createProject(url)).subscribe({
      next: (created) => void this.router.navigateByUrl(links.task(created.project, created.task)),
      error: (error: unknown) => {
        this.adding.set(false);
        this.error.set(apiErrorMessage(error, 'Failed to add the repository.'));
      },
    });
  }

  private createProject(url: string): Observable<CreatedTask> {
    return this.projects
      .createProject({ repository_url: url })
      .pipe(map(({ name, repository_task_name }) => ({ project: name, task: repository_task_name ?? name })));
  }

  private createTaskAndStartEvaluation(project: string, url: string): Observable<CreatedTask> {
    return this.tasks.createTask(project, { description: '', repository: url, wildcard: DEFAULT_WILDCARD }).pipe(
      switchMap(({ name }) =>
        this.tasks.startEvaluation(project, name).pipe(
          catchError((error: unknown) => {
            this.notify.failure('Failed to start the first evaluation', error);
            return of(null);
          }),
          map(() => ({ project, task: name })),
        ),
      ),
    );
  }
}
