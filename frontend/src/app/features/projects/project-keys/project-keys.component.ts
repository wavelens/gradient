/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, computed, inject, signal, viewChild } from '@angular/core';
import { ActivatedRoute } from '@angular/router';
import { accessTo, type CacheSubscriptionMode, PermissionEntry } from '@core/models';
import { injectProject } from '@core/resolvers/project-access.resolver';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { ConfigService } from '@core/services/config.service';
import { ProjectsService } from '@core/services/projects.service';
import { ButtonComponent, LoadStateComponent, PageLayoutComponent, SettingsSectionComponent } from '@gradient/ui/ui';
import { createMissingPermissionLoadStateError, isViewerProjectMember } from '@shared/access';
import { ApiKeyListComponent } from '@shared/api-keys/api-key-list.component';
import { SshKeyListComponent } from '@shared/ssh-keys/ssh-key-list.component';
import { type PermissionTargetOption } from '@shared/ui';
import { ProjectSettingsNavigationComponent } from '../project-settings-navigation/project-settings-navigation.component';

const sshKeyPermissionIds = ['viewProject', 'triggerEvaluation', 'openJobTerminal'];

const cacheModePermissionIds: Record<CacheSubscriptionMode, string[]> = {
  ReadWrite: ['viewCache', 'readStore', 'writeStore'],
  ReadOnly: ['viewCache', 'readStore'],
  WriteOnly: ['viewCache', 'writeStore'],
};

@Component({
  selector: 'app-project-keys',
  standalone: true,
  imports: [
    ApiKeyListComponent,
    ButtonComponent,
    LoadStateComponent,
    PageLayoutComponent,
    ProjectSettingsNavigationComponent,
    SettingsSectionComponent,
    SshKeyListComponent,
  ],
  templateUrl: './project-keys.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ProjectKeysComponent implements OnInit {
  private projectsService = inject(ProjectsService);
  private crumbs = inject(BreadcrumbsService);
  private config = inject(ConfigService);
  private project = injectProject();

  protected readonly projectName = inject(ActivatedRoute).snapshot.paramMap.get('project') ?? '';
  protected readonly apiKeyRequests = this.projectsService.getApiKeyRequests(this.projectName);
  protected readonly sshKeyRequests = this.projectsService.getSshKeyRequests(this.projectName);
  protected readonly fixedProjectNames = [this.projectName];

  canManageApiKeys = computed(() => accessTo(this.project(), 'manageProjectApiAndLoginKeys').canEdit);
  canManageSshKeys = computed(() => this.config.sshEnabled && this.canManageApiKeys());
  missingPermission = computed(() =>
    createMissingPermissionLoadStateError('project', isViewerProjectMember(this.project()), 'manageProjectApiAndLoginKeys'),
  );
  breadcrumb = computed(() => this.crumbs.projectSettings(this.projectName));
  projectOptions = computed<PermissionTargetOption[]>(() => {
    const project = this.project();
    return [{ name: this.projectName, label: project?.display_name || this.projectName, grantablePermissionIds: project?.permissions ?? null }];
  });
  holdablePermissionIds = computed(() => this.project()?.permissions ?? null);
  linkedCacheOptions = signal<PermissionTargetOption[]>([]);
  projectPermissions = signal<PermissionEntry[] | null>(null);
  projectPermissionsError = signal<unknown>(null);
  sshKeyList = viewChild(SshKeyListComponent);

  ngOnInit(): void {
    if (this.canManageApiKeys()) {
      this.projectsService.getSubscribedCaches(this.projectName).subscribe({
        next: (caches) =>
          this.linkedCacheOptions.set(
            caches
              .filter((cache) => cache.status === 'active')
              .map((cache) => ({
                name: cache.name,
                label: cache.display_name || cache.name,
                grantablePermissionIds: cacheModePermissionIds[cache.mode],
              })),
          ),
        error: () => {},
      });
    }
    if (this.canManageSshKeys()) this.loadProjectPermissions();
  }

  loadProjectPermissions(): void {
    this.projectPermissionsError.set(null);
    this.projectsService.getRoles(this.projectName).subscribe({
      next: (roles) =>
        this.projectPermissions.set(roles.available_permissions.filter((permission) => sshKeyPermissionIds.includes(permission.id))),
      error: (error: unknown) => this.projectPermissionsError.set(error),
    });
  }
}
