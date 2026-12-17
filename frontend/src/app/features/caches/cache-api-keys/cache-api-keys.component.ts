/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, inject } from '@angular/core';
import { ActivatedRoute } from '@angular/router';
import { injectCacheAccessData, injectCacheAccessTo } from '@core/resolvers/inject-access';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { CachesService } from '@core/services/caches.service';
import { ButtonComponent, LoadStateComponent, PageLayoutComponent, SettingsSectionComponent } from '@gradient/ui/ui';
import { createMissingPermissionLoadStateError, isViewerCacheMember } from '@shared/access';
import { ApiKeyListComponent } from '@shared/api-keys/api-key-list.component';
import { type PermissionTargetOption } from '@shared/ui';
import { BinaryCacheSettingsNavigationComponent } from '../cache-settings-navigation/cache-settings-navigation.component';

@Component({
  selector: 'app-cache-api-keys',
  standalone: true,
  imports: [ApiKeyListComponent, BinaryCacheSettingsNavigationComponent, ButtonComponent, LoadStateComponent, PageLayoutComponent, SettingsSectionComponent],
  template: `
    <gr-page-layout width="settings" [breadcrumb]="breadcrumb()" title="API Keys">
      <app-cache-settings-navigation slot="settings-navigation" [cacheUrlName]="cacheName" />
      @if (!access().canEdit) {
        <gr-load-state [error]="missingPermission()" />
      } @else {
        <gr-settings-section
          [card]="false"
          title="API Keys"
          data-testid="cache-api-keys"
          description="API keys of this cache belong to no user. They reach only this cache, for example to push build outputs from another CI system or to read the cache from deployment hosts."
        >
          @if (keyList.keys().length) {
            <button slot="actions" grButton label="Create API Key" icon="add" size="small" (click)="keyList.openCreateDialog()"></button>
          }
          <app-api-key-list
            #keyList
            [requests]="requests"
            [projects]="null"
            [caches]="cacheOptions()"
            [allowAllProjectsAndCaches]="false"
            [fixedCacheNames]="fixedCacheNames"
          />
        </gr-settings-section>
      }
    </gr-page-layout>
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class CacheApiKeysComponent {
  private crumbs = inject(BreadcrumbsService);
  private cacheAccess = injectCacheAccessData();

  protected readonly cacheName = inject(ActivatedRoute).snapshot.paramMap.get('cache') ?? '';
  protected readonly requests = inject(CachesService).getApiKeyRequestsClient(this.cacheName);
  protected readonly fixedCacheNames = [this.cacheName];

  access = injectCacheAccessTo('manageCacheKeys');
  missingPermission = computed(() => createMissingPermissionLoadStateError('cache', isViewerCacheMember(this.cacheAccess()?.cache), 'manageCacheKeys'));
  breadcrumb = computed(() => this.crumbs.cacheSettings(this.cacheName));
  cacheOptions = computed<PermissionTargetOption[]>(() => {
    const cache = this.cacheAccess()?.cache;
    return [{ name: this.cacheName, label: cache?.display_name || this.cacheName, grantablePermissionIds: cache?.permissions ?? null }];
  });
}
