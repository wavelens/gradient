/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, OnInit, inject, signal, computed, ChangeDetectionStrategy } from '@angular/core';
import { CommonModule } from '@angular/common';
import { ActivatedRoute, RouterModule } from '@angular/router';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { CachesService } from '@core/services/caches.service';
import { AuthService } from '@core/services/auth.service';
import { StarsService } from '@core/services/stars.service';
import { ConfigService } from '@core/services/config.service';
import { injectCacheAccess, injectCacheAccessData } from '@core/resolvers/inject-access';
import {
  BadgeComponent,
  ButtonComponent,
  CardGridComponent,
  CopyFieldComponent,
  DividerComponent,
  FormFieldComponent,
  LoadStateComponent,
  MessageBannerComponent,
  PageLayoutComponent,
  RowComponent,
  RowListComponent,
  TabSwitchComponent,
  SettingsSectionComponent,
  StatCardComponent,
} from '@gradient/ui/ui';
import {
  NoticeBannersComponent,
  LabelHelpComponent,
  MetricChartComponent,
  MetricSeries,
  StarButtonComponent,
  EntityNameComponent,
  entityKindToIconName,
  formatEntityLabel,
} from '@shared/ui';
import {
  StarTarget,
  CacheStatsResponse,
  CacheMetricPoint,
  StorageMetricPoint,
  CacheResponse,
  CacheSubscribersResponse,
  TrafficKind,
  UpstreamCacheItem,
} from '@core/models';
import { buildGradientCliInstallNetrcCommand, buildNixConfCacheSubstituterAndKeyLines, clockTime, formatBytes, formatCount, monthDay, plural, subscriptionModeLabel } from '@shared/text';
import { UseCacheDialogComponent } from './use-cache-dialog.component';
import { injectPendingSubscriptionRequestCount } from '../pending-subscription-request-count';
import { BINARY_CACHE_STAT_TILE_VALUE_EXPLANATIONS } from '../cache-storage-stat-explanations';
import { oneOf, queryParamSignal } from '@shared/routing';
import { FormsModule } from '@angular/forms';
import { links } from '@shared/routing';
import { EMPTY, catchError } from 'rxjs';
import {
  NonMemberBannerComponent,
  canOpenCacheMembersPage,
  getPublicPullThroughUpstreamEntries,
  isViewerCacheMember,
} from '@shared/access';

type Window = 'minutes' | 'hours' | 'days' | 'weeks';

const CHART_COLORS = {
  bytes: '--gr-chart-cyan',
  requests: '--gr-chart-green',
  storageBytes: '--gr-chart-orange',
  storagePackages: '--gr-chart-purple',
};

@Component({
  selector: 'app-cache-detail',
  standalone: true,
  imports: [
    NoticeBannersComponent,
    NonMemberBannerComponent,
    CommonModule,
    RouterModule,
    ButtonComponent,
    LabelHelpComponent,
    MetricChartComponent,
    PageLayoutComponent,
    BadgeComponent,
    MessageBannerComponent,
    CopyFieldComponent,
    SettingsSectionComponent,
    DividerComponent,
    FormFieldComponent,
    LoadStateComponent,
    StatCardComponent,
    CardGridComponent,
    TabSwitchComponent,
    StarButtonComponent,
    FormsModule,
    RowListComponent,
    RowComponent,
    UseCacheDialogComponent,
    EntityNameComponent,
  ],
  templateUrl: './cache-detail.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './cache-detail.component.scss',
})
export class CacheDetailComponent implements OnInit {
  protected readonly entityKindToIconName = entityKindToIconName;
  protected readonly formatEntityLabel = formatEntityLabel;
  protected readonly links = links;
  protected readonly binaryCacheStatTileValueExplanations = BINARY_CACHE_STAT_TILE_VALUE_EXPLANATIONS;
  protected readonly installNetrcCommandExplanation = "Run as root and replace <YOUR_TOKEN> with a cache-scoped key. An 'Any project' key can't read this cache. Click to see a declarative NixOS example.";
  private route = inject(ActivatedRoute);
  private cachesService = inject(CachesService);
  private crumbs = inject(BreadcrumbsService);
  private stars = inject(StarsService);
  private config = inject(ConfigService);
  protected authService = inject(AuthService);

  private access = injectCacheAccessData();
  protected editAccess = injectCacheAccess();
  cache = computed<CacheResponse | null>(() => this.access()?.cache ?? null);
  protected readonly isViewerCacheMember = isViewerCacheMember;
  canShowSettingsButton = computed(() => this.editAccess().canEdit || canOpenCacheMembersPage(this.cache(), this.authService.user()));
  private upstreamCaches = signal<UpstreamCacheItem[]>([]);
  protected publicDownloadEntries = computed(() => getPublicPullThroughUpstreamEntries(this.cache(), this.upstreamCaches()));
  statsLoading = signal(true);
  stats = signal<CacheStatsResponse | null>(null);
  statsError = signal<unknown>(null);
  readonly windows: { key: Window; label: string }[] = [
    { key: 'minutes', label: 'Minutes' },
    { key: 'hours', label: 'Hours' },
    { key: 'days', label: 'Days' },
    { key: 'weeks', label: 'Weeks' },
  ];
  readonly trafficOptions: { key: TrafficKind; label: string }[] = [
    { key: 'total', label: 'Total' },
    { key: 'external', label: 'External' },
  ];
  storageChartTimeWindow = queryParamSignal<Window>('storageWindow', 'hours', oneOf(this.windows.map((w) => w.key)));
  trafficChartTimeWindow = queryParamSignal<Window>('trafficChartTimeWindow', 'hours', oneOf(this.windows.map((w) => w.key)));
  traffic = queryParamSignal<TrafficKind>('traffic', 'total', oneOf(this.trafficOptions.map((o) => o.key)));
  starred = signal(false);
  subscribers = signal<CacheSubscribersResponse | null>(null);
  subscribersError = signal<unknown>(null);
  useDialogOpen = signal(false);
  protected readonly modeLabel = subscriptionModeLabel;
  protected readonly plural = plural;
  pendingSubscriptionRequestCount = injectPendingSubscriptionRequestCount();

  setStorageChartTimeWindow(value: unknown): void {
    this.storageChartTimeWindow.set(value as Window);
  }

  setTrafficChartTimeWindow(value: unknown): void {
    this.trafficChartTimeWindow.set(value as Window);
  }

  setTraffic(value: unknown): void {
    this.traffic.set(value as TrafficKind);
    this.loadStats();
  }

  // Only this cache's own key: the server re-signs everything it serves, paths
  // proxied from an upstream cache included, so a client never needs the key of a
  // cache we happen to proxy.
  trustedPublicKeys = computed(() => {
    const own = this.cache()?.public_key;
    return own ? [own] : [];
  });

  cacheName = '';
  breadcrumb = computed(() => this.crumbs.cache(this.cacheName));
  starTarget: StarTarget = { kind: 'cache', cache: '' };
  cacheUrl = '';
  serverUrl = '';

  nixConfSnippet = computed(() => buildNixConfCacheSubstituterAndKeyLines(this.cacheUrl, this.trustedPublicKeys()));

  get installNetrcCommand(): string {
    return buildGradientCliInstallNetrcCommand(this.serverUrl, this.cacheName, '<YOUR_TOKEN>');
  }

  activePoints = computed<CacheMetricPoint[]>(() => {
    const s = this.stats();
    if (!s) return [];
    return s[this.trafficChartTimeWindow()];
  });

  last60MinutesTrafficTotals = computed(() =>
    (this.stats()?.minutes ?? []).reduce(
      (total, p) => ({ bytes: total.bytes + p.bytes, requests: total.requests + p.requests }),
      { bytes: 0, requests: 0 },
    )
  );

  activeStoragePoints = computed<StorageMetricPoint[]>(() => {
    const s = this.stats();
    if (!s) return [];
    const key = `storage_${this.storageChartTimeWindow()}` as keyof CacheStatsResponse;
    return s[key] as StorageMetricPoint[];
  });

  trafficCategories = computed(() =>
    this.activePoints().map((p) => this.formatTime(p.time, this.trafficChartTimeWindow()))
  );
  trafficSeries = computed<MetricSeries[]>(() => [
    { name: 'Bytes served', data: this.activePoints().map((p) => p.bytes) },
    { name: 'Requests', data: this.activePoints().map((p) => p.requests), axis: 'right' },
  ]);

  storageCategories = computed(() =>
    this.activeStoragePoints().map((p) => this.formatTime(p.time, this.storageChartTimeWindow()))
  );
  storageSeries = computed<MetricSeries[]>(() => [
    { name: 'Bytes added', data: this.activeStoragePoints().map((p) => p.bytes) },
    { name: 'Packages added', data: this.activeStoragePoints().map((p) => p.packages), axis: 'right' },
  ]);

  readonly trafficColors = [CHART_COLORS.bytes, CHART_COLORS.requests];
  readonly storageColors = [CHART_COLORS.storageBytes, CHART_COLORS.storagePackages];

  readonly formatBytes = formatBytes;
  readonly formatCount = formatCount;
  readonly trafficSecondary = { title: 'Requests', valueFormatter: (v: number) => `${formatCount(v)} req` };
  readonly storageSecondary = { title: 'Packages', valueFormatter: (v: number) => `${formatCount(v)} pkg` };

  ngOnInit(): void {
    this.cacheName = this.route.snapshot.paramMap.get('cache') || '';
    this.starTarget = { kind: 'cache', cache: this.cacheName };
    this.stars.starred(this.starTarget).subscribe((starred) => this.starred.set(starred));
    this.serverUrl = this.config.serveUrl;
    this.cacheUrl = `${this.serverUrl}/cache/${this.cacheName}`;
    this.loadStats();
    this.loadSubscribers();
    if (this.cache()?.public && (this.cache()?.permissions?.length || this.authService.user()?.superuser)) {
      this.cachesService
        .getUpstreamCaches(this.cacheName)
        .pipe(catchError(() => EMPTY))
        .subscribe((list) => this.upstreamCaches.set(list));
    }
  }

  loadSubscribers(): void {
    this.subscribersError.set(null);
    this.cachesService.getSubscribers(this.cacheName).subscribe({
      next: (used) => this.subscribers.set(used),
      error: (error: unknown) => this.subscribersError.set(error),
    });
  }

  loadStats(): void {
    this.statsLoading.set(true);
    this.statsError.set(null);
    this.cachesService.getCacheStats(this.cacheName, this.traffic()).subscribe({
      next: (stats) => {
        this.stats.set(stats);
        this.statsLoading.set(false);
      },
      error: (error: unknown) => {
        this.statsError.set(error);
        this.statsLoading.set(false);
      },
    });
  }

  private formatTime(iso: string, window: Window): string {
    return window === 'minutes' || window === 'hours' ? clockTime(iso) : monthDay(iso);
  }
}
