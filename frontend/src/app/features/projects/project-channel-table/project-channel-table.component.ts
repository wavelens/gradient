/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, inject, input, signal } from '@angular/core';
import { RouterLink } from '@angular/router';
import { takeUntilDestroyed, toObservable } from '@angular/core/rxjs-interop';
import { catchError, distinctUntilChanged, forkJoin, map, of, switchMap } from 'rxjs';
import { BadgeComponent, TableComponent } from '@gradient/ui/ui';
import { EvalStatusBadgeComponent } from '@shared/ui';
import { links } from '@shared/routing';
import { commitLabel } from '@shared/evaluation';
import { CurrentTimeSignal, RelativeTimePipe } from '@shared/text';
import { runReloadIntervalWhileTabVisible } from '@shared/paging';
import { TasksService } from '@core/services/tasks.service';
import { TaskChannelResponse, TaskResponse } from '@core/models';
import { channelAgeSeverity } from '@features/tasks/task-channel-panel/channel-age';

interface ChannelRow {
  task: TaskResponse;
  channel: TaskChannelResponse | null;
}

@Component({
  selector: 'app-project-channel-table',
  standalone: true,
  imports: [RouterLink, BadgeComponent, TableComponent, EvalStatusBadgeComponent, RelativeTimePipe],
  templateUrl: './project-channel-table.component.html',
  styleUrl: './project-channel-table.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ProjectChannelTable {
  protected readonly links = links;
  protected readonly commitLabel = commitLabel;
  private tasksService = inject(TasksService);
  private now = inject(CurrentTimeSignal).currentTimeMilliseconds;

  project = input.required<string>();
  tasks = input.required<TaskResponse[]>();

  channelTasks = computed(() => this.tasks().filter((task) => task.kind === 'build_and_publish_channel'));
  rows = signal<ChannelRow[]>([]);

  constructor() {
    toObservable(this.channelTasks)
      .pipe(
        distinctUntilChanged((before, after) => before.map((task) => task.id).join() === after.map((task) => task.id).join()),
        switchMap((tasks) => this.fetchRows(tasks)),
        takeUntilDestroyed(),
      )
      .subscribe((rows) => this.rows.set(rows));
    runReloadIntervalWhileTabVisible(() => this.fetchRows(this.channelTasks()).pipe(map((rows) => this.rows.set(rows))));
  }

  protected ageSeverity(advancedAt: string) {
    return channelAgeSeverity(advancedAt, this.now());
  }

  private fetchRows(tasks: TaskResponse[]) {
    if (!tasks.length) return of([]);
    return forkJoin(
      tasks.map((task) =>
        this.tasksService.getTaskChannel(this.project(), task.name).pipe(
          map((channel): ChannelRow => ({ task, channel })),
          catchError(() => of<ChannelRow>({ task, channel: null })),
        ),
      ),
    );
  }
}
