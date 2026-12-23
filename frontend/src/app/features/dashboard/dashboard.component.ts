/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, inject, signal, viewChild } from '@angular/core';
import { ActivatedRoute, Router, RouterLink } from '@angular/router';
import { EMPTY } from 'rxjs';
import { runReloadIntervalWhileTabVisible } from '@shared/paging';
import { ButtonComponent, EmptyStateComponent, MessageBannerComponent } from '@gradient/ui/ui';
import { PendingUserDecisionsService } from '@core/services/pending-invites.service';
import { links } from '@shared/routing';
import { plural } from '@shared/text';
import { oauthErrorTextForValue } from '@shared/git-host-connections/git-host-oauth-error-messages';
import { DashboardStatsComponent } from './stats/dashboard-stats.component';
import { DashboardTaskTableComponent } from './task-table/dashboard-task-table.component';
import { DashboardActivityComponent } from './activity/dashboard-activity.component';
import { DashboardRailComponent } from './rail/dashboard-rail.component';
import { NoticeBannersComponent, entityKindToIconName } from '@shared/ui';
import { injectCanCreateProject } from '@shared/forms';
import { DashboardYearlyRecapCardComponent } from './yearly-recap-card/dashboard-yearly-recap-card.component';

@Component({
  selector: 'app-dashboard',
  standalone: true,
  imports: [
    NoticeBannersComponent,
    ButtonComponent,
    MessageBannerComponent,
    RouterLink,
    DashboardStatsComponent,
    DashboardTaskTableComponent,
    DashboardActivityComponent,
    DashboardRailComponent,
    EmptyStateComponent,
    DashboardYearlyRecapCardComponent,
  ],
  templateUrl: './dashboard.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './dashboard.component.scss',
})
export class DashboardComponent {
  // null until the rail answers; the router blocks load alongside it and give way if it reports first steps.
  newUser = signal<boolean | null>(null);
  protected readonly pending = inject(PendingUserDecisionsService);
  protected readonly links = links;
  protected readonly plural = plural;
  protected readonly entityKindToIconName = entityKindToIconName;
  protected readonly canCreateProject = injectCanCreateProject();

  private stats = viewChild(DashboardStatsComponent);
  private tasks = viewChild(DashboardTaskTableComponent);
  private activity = viewChild(DashboardActivityComponent);
  private rail = viewChild(DashboardRailComponent);
  private dashboardSectionComponentsWithErrorBannerNames = computed(() => [
    { component: this.stats(), name: 'statistics' },
    { component: this.activity(), name: 'activity' },
    { component: this.rail(), name: 'projects and caches' },
  ]);
  protected failedDashboardSectionComponents = computed(() =>
    this.dashboardSectionComponentsWithErrorBannerNames().filter((section) => section.component?.failed()),
  );
  protected failedSectionNamesForErrorBanner = computed(() =>
    new Intl.ListFormat('en', { type: 'conjunction' }).format(this.failedDashboardSectionComponents().map((section) => section.name)),
  );

  protected retryFailedSections(): void {
    for (const section of this.failedDashboardSectionComponents()) section.component?.load();
  }

  private route = inject(ActivatedRoute);
  private router = inject(Router);
  protected gitHostOauthConnectionErrorText = signal<string | null>(null);

  constructor() {
    const oauthError = this.route.snapshot.queryParamMap.get('oauth_error');
    if (oauthError !== null) {
      this.gitHostOauthConnectionErrorText.set(oauthErrorTextForValue(oauthError) ?? null);
      void this.router.navigate([], {
        relativeTo: this.route,
        queryParams: { oauth_error: null },
        queryParamsHandling: 'merge',
        replaceUrl: true,
      });
    }
    runReloadIntervalWhileTabVisible(() => this.tasks()?.reloadSilentlyKeepingContentOnError() ?? EMPTY);
    for (const section of [this.stats, this.rail]) {
      runReloadIntervalWhileTabVisible(() => section()?.reloadSilentlyKeepingContentOnError() ?? EMPTY, 5 * 60_000);
    }
  }
}
