/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, effect, inject, input, model, output, signal, untracked } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { RouterLink } from '@angular/router';
import { finalize } from 'rxjs';
import { ButtonComponent, CopyFieldComponent, DialogComponent, FormFieldComponent, InputDirective, SelectComponent } from '@gradient/ui/ui';
import { GitHostConnectionSummary, ProjectTaskRepositorySummary } from '@core/models';
import { apiErrorMessage } from '@core/services/api.service';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { ProjectGitRepositoryService } from '@core/services/project-git-repository.service';
import { fieldChecks, firstFieldError } from '@shared/forms';
import { gitHostConnectionPickerOptions } from '@shared/git-host-connections/git-host-connection-health';
import { links } from '@shared/routing';
import { repositoryUrlError } from '@shared/text';
import { LabelHelpComponent } from '@shared/ui';

const EXAMPLE_FILE = '[tasks.main]';
const TYPING_PAUSE_MS = 400;

@Component({
  selector: 'app-add-project-repository-dialog',
  standalone: true,
  imports: [ButtonComponent, CopyFieldComponent, DialogComponent, FormFieldComponent, FormsModule, InputDirective, LabelHelpComponent, RouterLink, SelectComponent],
  templateUrl: './add-project-repository-dialog.component.html',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class AddProjectRepositoryDialogComponent {
  private readonly repositories = inject(ProjectGitRepositoryService);
  private readonly gitHostConnections = inject(GitHostConnectionsApi);

  readonly visible = model(false);
  readonly projectUrlName = input.required<string>();
  readonly listedRepositories = input<ProjectTaskRepositorySummary[]>([]);
  readonly repositoryAdded = output<ProjectTaskRepositorySummary>();

  protected readonly exampleFile = EXAMPLE_FILE;
  protected readonly url = signal('');
  protected readonly urlChecked = signal(false);
  protected readonly repositoryOfConnections = signal<string | undefined>(undefined);
  protected readonly adding = signal(false);
  protected readonly error = signal<string | null>(null);
  protected readonly manuallyPickedConnection = signal<string | undefined>(undefined);
  protected readonly connections = signal<GitHostConnectionSummary[]>([]);
  private readonly fittingConnections = signal<GitHostConnectionSummary[] | null>(null);
  protected readonly selectedConnectionId = computed(() => {
    const fitting = this.fittingConnections();
    return this.manuallyPickedConnection() ?? (fitting?.length === 1 ? fitting[0].id : '');
  });
  protected readonly connectionsError = signal<string | null>(null);
  protected readonly connectionsPageLink = computed(() => links.projectPage(this.projectUrlName(), 'git-host-connections'));
  protected readonly noConnectionFits = computed(
    () => this.repositoryOfConnections() !== undefined && this.fittingConnections()?.length === 0,
  );
  protected readonly connectionOptions = computed(() =>
    gitHostConnectionPickerOptions(
      this.connections(),
      this.selectedConnectionId(),
      this.noConnectionFits() ? 'No connection' : 'Automatic by Git host',
    ),
  );
  private readonly checkedUrlError = computed(() => {
    const url = this.url().trim();
    if (!url) return 'Enter the repository URL.';
    return firstFieldError(url, fieldChecks.remoteRepository, (value) => repositoryUrlError(String(value)));
  });
  protected readonly urlError = computed(() => {
    const url = this.url().trim();
    if (this.listedRepositories().some((entry) => entry.repository === url)) return 'This project already has this repository.';
    return this.urlChecked() ? this.checkedUrlError() : null;
  });

  constructor() {
    effect(() => {
      if (this.visible()) untracked(() => this.clearForm());
    });
    effect((onCleanup) => {
      const url = this.url().trim();
      if (this.checkedUrlError() || this.urlError()) return;
      const typingPause = setTimeout(() => this.repositoryOfConnections.set(url), TYPING_PAUSE_MS);
      onCleanup(() => clearTimeout(typingPause));
    });
    effect((onCleanup) => {
      if (!this.visible()) return;
      const request = this.gitHostConnections.list({ type: 'project', name: this.projectUrlName() }, this.repositoryOfConnections()).subscribe({
        next: (connections) => {
          this.connections.set(connections);
          if (this.repositoryOfConnections()) this.fittingConnections.set(connections.filter((connection) => connection.repository_fit?.fits));
          this.connectionsError.set(null);
        },
        error: (error: unknown) => this.connectionsError.set(apiErrorMessage(error, 'Failed to load Git host connections.')),
      });
      onCleanup(() => request.unsubscribe());
    });
  }

  protected changeUrl(url: string): void {
    this.url.set(url);
    this.repositoryOfConnections.set(undefined);
    this.fittingConnections.set(null);
  }

  protected checkUrl(): void {
    if (this.url().trim()) this.urlChecked.set(true);
  }

  protected add(): void {
    this.urlChecked.set(true);
    if (this.adding() || this.urlError()) return;
    this.adding.set(true);
    this.error.set(null);
    this.repositories
      .add(this.projectUrlName(), this.url().trim(), this.selectedConnectionId() || null)
      .pipe(finalize(() => this.adding.set(false)))
      .subscribe({
        next: (added) => {
          this.visible.set(false);
          this.repositoryAdded.emit(added);
        },
        error: (error: unknown) => this.error.set(apiErrorMessage(error, 'Failed to add the repository.')),
      });
  }

  private clearForm(): void {
    this.url.set('');
    this.urlChecked.set(false);
    this.repositoryOfConnections.set(undefined);
    this.error.set(null);
    this.manuallyPickedConnection.set(undefined);
    this.connections.set([]);
    this.fittingConnections.set(null);
    this.connectionsError.set(null);
  }
}
