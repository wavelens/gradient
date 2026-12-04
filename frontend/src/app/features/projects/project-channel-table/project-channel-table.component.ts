/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, inject, input, signal } from '@angular/core';
import { RouterLink } from '@angular/router';
import { takeUntilDestroyed, toObservable } from '@angular/core/rxjs-interop';
import { EMPTY, catchError, distinctUntilChanged, map, switchMap, tap } from 'rxjs';
import { BadgeComponent, ButtonComponent, MessageBannerComponent, TableComponent } from '@gradient/ui/ui';
import { EvalStatusBadgeComponent } from '@shared/ui';
import { links } from '@shared/routing';
import { commitLabel } from '@shared/evaluation';
import { CurrentTimeSignal, RelativeTimePipe } from '@shared/text';
import { runReloadIntervalWhileTabVisible } from '@shared/paging';
import { ProjectsService } from '@core/services/projects.service';
import { ProjectResponse, TaskChannelSummary } from '@core/models';
import { channelAgeSeverity } from '@features/tasks/task-channel-panel/channel-age';

@Component({
  selector: 'app-project-channel-table',
  standalone: true,
  imports: [RouterLink, BadgeComponent, ButtonComponent, MessageBannerComponent, TableComponent, EvalStatusBadgeComponent, RelativeTimePipe],
  templateUrl: './project-channel-table.component.html',
  styleUrl: './project-channel-table.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ProjectChannelTable {
  protected readonly links = links;
  protected readonly commitLabel = commitLabel;
  private projects = inject(ProjectsService);
  private now = inject(CurrentTimeSignal).currentTimeMilliseconds;

  project = input.required<ProjectResponse>();

  channels = signal<TaskChannelSummary[]>([]);
  channelsFetchFailed = signal(false);
  channelsVisible = computed(() => this.channels().length > 0 || (this.channelsFetchFailed() && this.project().enable_nix_channels));

  constructor() {
    toObservable(computed(() => this.project().name))
      .pipe(
        distinctUntilChanged(),
        tap(() => {
          this.channels.set([]);
          this.channelsFetchFailed.set(false);
        }),
        switchMap(() => this.fetchChannels()),
        takeUntilDestroyed(),
      )
      .subscribe();
    runReloadIntervalWhileTabVisible(() => this.fetchChannels());
  }

  retryChannelList(): void {
    this.fetchChannels().subscribe();
  }

  protected ageSeverity(advancedAt: string) {
    return channelAgeSeverity(advancedAt, this.now());
  }

  private fetchChannels() {
    return this.projects.listPublishedChannels(this.project().name).pipe(
      map((channels) => {
        this.channels.set(channels);
        this.channelsFetchFailed.set(false);
      }),
      catchError(() => {
        this.channelsFetchFailed.set(true);
        return EMPTY;
      }),
    );
  }
}
