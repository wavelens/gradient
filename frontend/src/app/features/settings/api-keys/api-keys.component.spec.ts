/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { By } from '@angular/platform-browser';
import { Observable, of, throwError } from 'rxjs';
import { ProjectsService } from '@core/services/projects.service';
import { CachesService } from '@core/services/caches.service';
import { ApiKeyInfo } from '@core/models';
import { ApiKeyListComponent } from '@shared/api-keys/api-key-list.component';
import { ApiKeysComponent } from './api-keys.component';

const key: ApiKeyInfo = {
  id: 'k1',
  name: 'CI key',
  managed: false,
  permissions: [],
  cache_permissions: [],
  projects: [{ project: 'web', permissions: ['viewProject'] }],
  caches: [],
  created_at: '2026-01-01T00:00:00',
  allowed_ips: [],
};

function setup(queryParams: Record<string, string> = {}, getAllCaches: () => Observable<unknown> = () => of([{ name: 'main', display_name: '' }])) {
  TestBed.configureTestingModule({
    imports: [ApiKeysComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      { provide: ProjectsService, useValue: { getAllProjects: () => of([{ name: 'web', display_name: 'Web Shop', permissions: ['viewProject'] }]) } },
      { provide: CachesService, useValue: { getAllCaches } },
    ],
  });
  Object.defineProperty(TestBed.inject(ActivatedRoute).snapshot, 'queryParamMap', { value: convertToParamMap(queryParams) });
  const http = TestBed.inject(HttpTestingController);
  const fixture = TestBed.createComponent(ApiKeysComponent);
  fixture.detectChanges();
  const list = fixture.debugElement.query(By.directive(ApiKeyListComponent)).componentInstance as ApiKeyListComponent;
  return { fixture, http, list };
}

describe('ApiKeysComponent', () => {
  it('hands a failed cache list to the picker and loads it again on retry', () => {
    let attempts = 0;
    const refused = new Error('down');
    const { fixture, list } = setup({}, () => (++attempts === 1 ? throwError(() => refused) : of([{ name: 'main', display_name: '' }])));
    expect(list.cachesLoadError()).toBe(refused);
    list.retryCachesLoad.emit();
    fixture.detectChanges();
    expect(list.cachesLoadError()).toBeNull();
    expect(list.caches()?.map((cache) => cache.name)).toEqual(['main']);
  });

  it('lists the keys of the signed-in user from /user/keys with project and cache options', () => {
    const { fixture, http, list } = setup();
    http.expectOne((request) => request.url.endsWith('/user/keys/permissions')).flush({ error: false, message: { available_permissions: [], availableCache: [], server_wide_permissions: [] } });
    http.expectOne((request) => request.url.endsWith('/user/keys')).flush({ error: false, message: [key] });
    fixture.detectChanges();
    expect(list.projects()).toEqual([{ name: 'web', label: 'Web Shop', grantablePermissionIds: ['viewProject'] }]);
    expect(list.caches()).toEqual([{ name: 'main', label: 'main', grantablePermissionIds: null }]);
    const root = fixture.nativeElement as HTMLElement;
    expect(root.querySelector('gr-row gr-badge')?.textContent).toContain('Projects: Web Shop');
    root.querySelector<HTMLButtonElement>('button[slot="actions"]')!.click();
    expect(list.showDialog()).toBe(true);
  });

  it('sends a new key to /user/keys', () => {
    const { http, list } = setup({ cache: 'main' });
    expect(list.showDialog()).toBe(true);
    list.formName = 'laptop';
    list.saveKey();
    const request = http.expectOne((r) => r.method === 'POST' && r.url.endsWith('/user/keys'));
    expect(request.request.body).toEqual({ name: 'laptop', permissions: [], cache_permissions: [], projects: [], caches: [{ cache: 'main', permissions: ['viewCache', 'readStore'] }], allowed_ips: [] });
  });
});
