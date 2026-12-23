/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, inject, input, output, signal } from '@angular/core';
import { tap } from 'rxjs';
import { ButtonComponent, MessageBannerComponent } from '@gradient/ui/ui';
import { commitLabel } from '@shared/evaluation';
import { runReloadIntervalWhileTabVisible } from '@shared/paging';
import { RelativeTimePipe } from '@shared/text';
import { NotifyService } from '@core/services/notify.service';
import { TasksService } from '@core/services/tasks.service';
import { PendingForkCommit } from '@core/models';

@Component({
  selector: 'app-fork-pull-request-approval',
  standalone: true,
  imports: [ButtonComponent, MessageBannerComponent, RelativeTimePipe],
  templateUrl: './fork-pull-request-approval.component.html',
  styleUrl: './fork-pull-request-approval.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ForkPullRequestApprovalComponent implements OnInit {
  protected readonly commitLabel = commitLabel;
  private tasks = inject(TasksService);
  private notify = inject(NotifyService);

  project = input.required<string>();
  task = input.required<string>();
  approved = output<void>();

  pendingApprovalCommits = signal<PendingForkCommit[]>([]);
  sendingCommitId = signal<string | null>(null);

  constructor() {
    runReloadIntervalWhileTabVisible(() => this.load());
  }

  ngOnInit(): void {
    this.load().subscribe({
      error: (error: unknown) => this.notify.failure('Failed to load commits that wait for approval', error),
    });
  }

  approve(commit: PendingForkCommit): void {
    this.sendingCommitId.set(commit.id);
    this.tasks.approvePullRequestCommit(this.project(), this.task(), commit.id).subscribe({
      next: () => {
        this.sendingCommitId.set(null);
        this.pendingApprovalCommits.update((commits) => commits.filter(({ id }) => id !== commit.id));
        this.notify.success('Commit approved');
        this.approved.emit();
      },
      error: (error: unknown) => {
        this.sendingCommitId.set(null);
        this.notify.failure('Failed to approve commit', error);
        this.load().subscribe({ error: () => undefined });
      },
    });
  }

  private load() {
    return this.tasks
      .listCommitsWaitingForApproval(this.project(), this.task())
      .pipe(tap((commits) => this.pendingApprovalCommits.set(commits)));
  }
}
