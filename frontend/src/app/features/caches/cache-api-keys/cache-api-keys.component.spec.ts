/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { By } from '@angular/platform-browser';
import { of } from 'rxjs';
import { cacheAccessData } from '@core/resolvers/access-route.testing';
import { ApiService } from '@core/services/api.service';
import { createApiKeyRequests } from '@core/services/api-key-requests';
import { AuthService } from '@core/services/auth.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { CachesService } from '@core/services/caches.service';
import { ApiKeyListComponent } from '@shared/api-keys/api-key-list.component';
import { CacheApiKeysComponent } from './cache-api-keys.component';
import { apiPath } from '@core/services/api-path';

function setup(canEdit: boolean) {
  const api = { get: vi.fn(() => of([])), post: vi.fn(), patch: vi.fn(), delete: vi.fn() };
  TestBed.configureTestingModule({
    imports: [CacheApiKeysComponent],
    providers: [
      provideRouter([]),
      { provide: ApiService, useValue: api },
      {
        provide: CachesService,
        useValue: { getSubscriptionRequests: () => of([]), getApiKeyRequestsClient: (cache: string) => createApiKeyRequests(api as unknown as ApiService, apiPath`caches/${cache}/api-keys`) },
      },
      { provide: BreadcrumbsService, useValue: { cacheSettings: () => [] } },
      { provide: AuthService, useValue: { user: signal(null) } },
      {
        provide: ActivatedRoute,
        useValue: {
          snapshot: { paramMap: convertToParamMap({ cache: 'main' }) },
          parent: { data: of(cacheAccessData({ managed: false, canEdit, canTrigger: canEdit }, { name: 'main', display_name: 'Main Cache', role: 'Admin' })) },
        },
      },
    ],
  });
  const fixture = TestBed.createComponent(CacheApiKeysComponent);
  fixture.detectChanges();
  return { fixture, api };
}

describe('CacheApiKeysComponent', () => {
  it('lists the cache API keys with the cache locked and no projects block', () => {
    const { fixture, api } = setup(true);
    const list = fixture.debugElement.query(By.directive(ApiKeyListComponent)).componentInstance as ApiKeyListComponent;
    expect(api.get).toHaveBeenCalledWith(apiPath`caches/main/api-keys`);
    expect(list.projects()).toBeNull();
    expect(list.fixedCacheNames()).toEqual(['main']);
    expect(list.caches()?.map((option) => [option.name, option.label])).toEqual([['main', 'Main Cache']]);
    expect(list.allowAllProjectsAndCaches()).toBe(false);
  });

  it('names the missing permission instead of the list for a member without manageCacheKeys', () => {
    const { fixture, api } = setup(false);
    expect(fixture.debugElement.query(By.directive(ApiKeyListComponent))).toBeNull();
    expect(api.get).not.toHaveBeenCalled();
  });
});
