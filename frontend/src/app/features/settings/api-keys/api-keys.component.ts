/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, inject, signal } from '@angular/core';
import { ActivatedRoute } from '@angular/router';
import { UserService } from '@core/services/user.service';
import { ProjectsService } from '@core/services/projects.service';
import { CachesService } from '@core/services/caches.service';
import { ButtonComponent, PageLayoutComponent } from '@gradient/ui/ui';
import { type PermissionTargetOption } from '@shared/ui';
import { ApiKeyListComponent } from '@shared/api-keys/api-key-list.component';
import { SettingsNavComponent } from '../settings-nav/settings-nav.component';

@Component({
  selector: 'app-api-keys',
  standalone: true,
  imports: [SettingsNavComponent, PageLayoutComponent, ButtonComponent, ApiKeyListComponent],
  template: `
    <gr-page-layout width="settings" title="API Keys">
      <app-settings-nav slot="banner" />
      @if (keyList.keys().length) {
        <button slot="actions" grButton label="Create API Key" icon="add" (click)="keyList.openCreateDialog()"></button>
      }
      <app-api-key-list
        #keyList
        [requests]="requests"
        [projects]="projectOptions()"
        [caches]="cacheOptions()"
        [preselectedCacheName]="preselectedCacheName"
        showCreateCacheButton
        (cacheCreated)="loadCacheOptions()"
        [projectsLoadError]="projectsLoadError()"
        [cachesLoadError]="cachesLoadError()"
        (retryProjectsLoad)="loadProjectOptions()"
        (retryCachesLoad)="loadCacheOptions()"
      />
    </gr-page-layout>
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ApiKeysComponent implements OnInit {
  private projectsService = inject(ProjectsService);
  private cachesService = inject(CachesService);
  protected requests = inject(UserService).apiKeys;
  protected preselectedCacheName = inject(ActivatedRoute).snapshot.queryParamMap.get('cache');
  projectOptions = signal<PermissionTargetOption[]>([]);
  cacheOptions = signal<PermissionTargetOption[]>([]);
  projectsLoadError = signal<unknown>(null);
  cachesLoadError = signal<unknown>(null);

  ngOnInit(): void {
    this.loadProjectOptions();
    this.loadCacheOptions();
  }

  loadProjectOptions(): void {
    this.projectsLoadError.set(null);
    this.projectsService.getAllProjects().subscribe({
      next: (projects) =>
        this.projectOptions.set(projects.map((p) => ({ name: p.name, label: p.display_name || p.name, grantablePermissionIds: p.permissions }))),
      error: (error: unknown) => this.projectsLoadError.set(error),
    });
  }

  loadCacheOptions(): void {
    this.cachesLoadError.set(null);
    this.cachesService.getAllCaches().subscribe({
      next: (caches) => this.cacheOptions.set(caches.map((c) => ({ name: c.name, label: c.display_name || c.name, grantablePermissionIds: null }))),
      error: (error: unknown) => this.cachesLoadError.set(error),
    });
  }
}
