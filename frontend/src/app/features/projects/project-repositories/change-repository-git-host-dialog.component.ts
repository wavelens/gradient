/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, effect, inject, input, model, output, signal, untracked } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { RouterLink } from '@angular/router';
import { finalize } from 'rxjs';
import { ButtonComponent, DialogComponent, FormFieldComponent, SelectComponent } from '@gradient/ui/ui';
import { ProjectTaskRepositorySummary } from '@core/models';
import { apiErrorMessage } from '@core/services/api.service';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { ProjectGitRepositoryService } from '@core/services/project-git-repository.service';
import { gitHostConnectionPickerOptions } from '@shared/git-host-connections/git-host-connection-health';
import { links } from '@shared/routing';

@Component({
  selector: 'app-change-repository-git-host-dialog',
  standalone: true,
  imports: [ButtonComponent, DialogComponent, FormFieldComponent, FormsModule, RouterLink, SelectComponent],
  templateUrl: './change-repository-git-host-dialog.component.html',
  changeDetection: ChangeDetectionStrategy.OnPush,
  styles: '.repository-url { overflow-wrap: anywhere; }',
})
export class ChangeRepositoryGitHostDialogComponent {
  private readonly repositories = inject(ProjectGitRepositoryService);
  private readonly gitHostConnections = inject(GitHostConnectionsApi);

  readonly repository = model.required<ProjectTaskRepositorySummary | null>();
  readonly projectUrlName = input.required<string>();
  readonly repositorySaved = output<ProjectTaskRepositorySummary>();

  protected readonly connectionOptions = signal<{ label: string; value: string }[] | null>(null);
  protected readonly selectedConnectionId = signal('');
  protected readonly suggestedConnectionId = signal<string | null>(null);
  protected readonly saving = signal(false);
  protected readonly error = signal<string | null>(null);
  protected readonly connectionsPageLink = computed(() => links.projectPage(this.projectUrlName(), 'git-host-connections'));
  protected readonly canSaveConnection = computed(
    () =>
      this.connectionOptions() !== null &&
      !this.saving() &&
      this.selectedConnectionId() !== (this.repository()?.git_host_connection ?? ''),
  );

  constructor() {
    effect((onCleanup) => {
      const repository = this.repository();
      if (!repository) return;
      const connection = repository.git_host_connection ?? null;
      untracked(() => {
        this.selectedConnectionId.set(connection ?? '');
        this.suggestedConnectionId.set(null);
        this.connectionOptions.set(null);
        this.error.set(null);
      });
      const request = this.gitHostConnections.list({ type: 'project', name: this.projectUrlName() }, repository.repository).subscribe({
        next: (connections) => {
          this.connectionOptions.set(gitHostConnectionPickerOptions(connections, connection));
          const fitting = connections.filter((option) => option.repository_fit?.fits);
          if (connection || fitting.length !== 1) return;
          this.suggestedConnectionId.set(fitting[0].id);
          this.selectedConnectionId.set(fitting[0].id);
        },
        error: (error: unknown) => this.error.set(apiErrorMessage(error, 'Failed to load Git host connections.')),
      });
      onCleanup(() => request.unsubscribe());
    });
  }

  protected save(): void {
    const repository = this.repository();
    if (!repository || !this.canSaveConnection()) return;
    this.saving.set(true);
    this.error.set(null);
    this.repositories
      .setGitRepoHostConnection(this.projectUrlName(), repository.id, this.selectedConnectionId() || null)
      .pipe(finalize(() => this.saving.set(false)))
      .subscribe({
        next: (saved) => {
          this.repository.set(null);
          this.repositorySaved.emit(saved);
        },
        error: (error: unknown) => this.error.set(apiErrorMessage(error, 'Failed to save the connection.')),
      });
  }
}
