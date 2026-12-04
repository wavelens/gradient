/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, computed, inject, input, signal } from '@angular/core';
import { RouterLink } from '@angular/router';
import { catchError, forkJoin, map, of, switchMap, tap } from 'rxjs';
import { BadgeComponent, ButtonComponent, CopyFieldComponent, MessageBannerComponent } from '@gradient/ui/ui';
import { EvalStatusBadgeComponent } from '@shared/ui';
import { isViewerProjectMember } from '@shared/access';
import { links } from '@shared/routing';
import { commitLabel } from '@shared/evaluation';
import { CurrentTimeSignal, RelativeTimePipe, buildNixConfCacheSubstituterAndKeyLines } from '@shared/text';
import { runReloadIntervalWhileTabVisible } from '@shared/paging';
import { TasksService } from '@core/services/tasks.service';
import { ProjectsService } from '@core/services/projects.service';
import { CachesService } from '@core/services/caches.service';
import { ConfigService } from '@core/services/config.service';
import { TaskChannelResponse, TaskDetailsResponse } from '@core/models';
import { channelAgeSeverity } from './channel-age';

const HISTORY_SHOWN = 10;

@Component({
  selector: 'app-task-channel-panel',
  standalone: true,
  imports: [RouterLink, BadgeComponent, ButtonComponent, CopyFieldComponent, MessageBannerComponent, EvalStatusBadgeComponent, RelativeTimePipe],
  templateUrl: './task-channel-panel.component.html',
  styleUrl: './task-channel-panel.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class TaskChannelPanelComponent implements OnInit {
  protected readonly links = links;
  protected readonly commitLabel = commitLabel;
  private tasks = inject(TasksService);
  private projects = inject(ProjectsService);
  private caches = inject(CachesService);
  private config = inject(ConfigService);
  private now = inject(CurrentTimeSignal).currentTimeMilliseconds;

  project = input.required<string>();
  task = input.required<TaskDetailsResponse>();

  channel = signal<TaskChannelResponse | null>(null);
  loadError = signal<unknown>(null);
  nixConfLines = signal<string | null>(null);

  currentUpdate = computed(() => this.channel()?.current_update ?? null);
  ageSeverity = computed(() => {
    const update = this.currentUpdate();
    return update ? channelAgeSeverity(update.advanced_at, this.now()) : 'neutral';
  });
  channelStayedOnOldCommit = computed(() => {
    const channel = this.channel();
    const latest = channel?.latest_evaluation;
    if (!latest || latest.commit === channel.current_update?.commit) return false;
    return latest.status === 'Failed' || latest.status === 'Aborted' || latest.failed_builds > 0;
  });
  nixChannelAddCommand = computed(() => {
    const channel = this.channel();
    return channel ? `nix-channel --add ${channel.url} ${this.task().name}` : '';
  });
  flakeInputLine = computed(() => {
    const channel = this.channel();
    return channel ? `inputs.${this.task().name} = { url = "${channel.url}/nixexprs.tar.xz"; flake = false; };` : '';
  });
  shownHistory = computed(() => (this.channel()?.history ?? []).slice(0, HISTORY_SHOWN));

  constructor() {
    runReloadIntervalWhileTabVisible(() => this.fetchChannel());
  }

  ngOnInit(): void {
    this.load();
    this.loadNixConfLinesForMembers();
  }

  load(): void {
    this.loadError.set(null);
    this.fetchChannel().subscribe({ error: (error: unknown) => this.loadError.set(error) });
  }

  private fetchChannel() {
    return this.tasks.getTaskChannel(this.project(), this.task().name).pipe(tap((channel) => this.channel.set(channel)));
  }

  private loadNixConfLinesForMembers(): void {
    if (!isViewerProjectMember(this.task())) return;
    this.projects
      .getSubscribedCaches(this.project())
      .pipe(
        map((subscriptions) => subscriptions.filter((cache) => cache.status === 'active' && cache.mode !== 'ReadOnly')),
        switchMap((subscriptions) =>
          subscriptions.length
            ? forkJoin(
                subscriptions.map((cache) =>
                  this.caches.getCache(cache.name).pipe(
                    map((details) => ({ url: `${this.config.serveUrl}/cache/${cache.name}`, key: details.public_key })),
                    catchError(() => of({ url: `${this.config.serveUrl}/cache/${cache.name}`, key: null })),
                  ),
                ),
              )
            : of([]),
        ),
        catchError(() => of([])),
      )
      .subscribe((caches) => {
        if (!caches.length) return;
        const keys = caches.flatMap((cache) => (cache.key ? [cache.key] : []));
        this.nixConfLines.set(buildNixConfCacheSubstituterAndKeyLines(caches.map((cache) => cache.url).join(' '), keys));
      });
  }
}
