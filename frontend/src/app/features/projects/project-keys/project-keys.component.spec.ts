/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, provideRouter } from '@angular/router';
import { By } from '@angular/platform-browser';
import { Observable, of } from 'rxjs';
import type { Permission } from '@core/models';
import { projectRouteStub } from '@core/resolvers/access-route.testing';
import { ApiService } from '@core/services/api.service';
import { AuthService } from '@core/services/auth.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { ConfigService } from '@core/services/config.service';
import { ApiKeyListComponent } from '@shared/api-keys/api-key-list.component';
import { SshKeyListComponent } from '@shared/ssh-keys/ssh-key-list.component';
import { ProjectKeysComponent } from './project-keys.component';
import { apiPath } from '@core/services/api-path';

const projectPermissions = [{ id: 'viewProject', mutating: false, permission_explanation: '' }, { id: 'triggerEvaluation', mutating: true, permission_explanation: '' }];
const catalog = {
  available_permissions: projectPermissions,
  availableCache: [{ id: 'viewCache', mutating: false, permission_explanation: '' }],
  server_wide_permissions: [{ id: 'createProject', mutating: true, permission_explanation: '' }],
};
const subscribedCaches = [
  { name: 'main', display_name: 'Main Cache', status: 'active', mode: 'ReadWrite' },
  { name: 'pull', display_name: '', status: 'active', mode: 'ReadOnly' },
  { name: 'push', display_name: '', status: 'active', mode: 'WriteOnly' },
  { name: 'waiting', display_name: '', status: 'pending', mode: 'ReadWrite' },
];

function setup(permissions: Permission[], { sshEnabled = true } = {}) {
  const responses: Record<string, Observable<unknown>> = {
    'user/keys/permissions': of(catalog),
    'projects/acme/subscribe': of(subscribedCaches),
  };
  const api = {
    get: vi.fn((path: string) => responses[path] ?? of([])),
    post: vi.fn(() => of({ id: 's1', name: 'builder', fingerprint: 'SHA256:x', created_at: '', permissions: ['viewProject'] })),
    patch: vi.fn(),
    delete: vi.fn(() => of('ok')),
  };
  TestBed.configureTestingModule({
    imports: [ProjectKeysComponent],
    providers: [
      provideRouter([]),
      { provide: ApiService, useValue: api },
      { provide: BreadcrumbsService, useValue: { projectSettings: () => [] } },
      { provide: AuthService, useValue: { user: signal(null) } },
      { provide: ConfigService, useValue: { sshEnabled, execEnabled: true, serveUrl: 'https://ci.example.com', apiBaseUrl: 'https://ci.example.com/api/v1' } },
      { provide: ActivatedRoute, useValue: projectRouteStub('acme', { managed: false, canEdit: false, canTrigger: false }, { permissions, role: 'Admin', display_name: 'Acme' }) },
    ],
  });
  const fixture = TestBed.createComponent(ProjectKeysComponent);
  fixture.detectChanges();
  return { fixture, api };
}

describe('ProjectKeysComponent', () => {
  it('lists project API keys with the project locked and only the linked caches as options', () => {
    const { fixture, api } = setup(['viewProject', 'manageProjectApiAndLoginKeys', 'triggerEvaluation'], { sshEnabled: false });
    const list = fixture.debugElement.query(By.directive(ApiKeyListComponent)).componentInstance as ApiKeyListComponent;
    expect(api.get).toHaveBeenCalledWith(apiPath`projects/acme/api-keys`);
    expect(list.projects()).toEqual([{ name: 'acme', label: 'Acme', grantablePermissionIds: ['viewProject', 'manageProjectApiAndLoginKeys', 'triggerEvaluation'] }]);
    expect(list.fixedProjectNames()).toEqual(['acme']);
    expect(list.caches()).toEqual([
      { name: 'main', label: 'Main Cache', grantablePermissionIds: ['viewCache', 'readStore', 'writeStore'] },
      { name: 'pull', label: 'pull', grantablePermissionIds: ['viewCache', 'readStore'] },
      { name: 'push', label: 'push', grantablePermissionIds: ['viewCache', 'writeStore'] },
    ]);
    expect(list.allowAllProjectsAndCaches()).toBe(false);
    expect(list.serverWidePermissions()).toEqual([]);
    expect(list.requests().reach).toBeUndefined();
    expect(fixture.debugElement.query(By.directive(SshKeyListComponent))).toBeNull();
  });

  it('shows no project keys to a member who manages only the Git clone key', () => {
    const { fixture } = setup(['viewProject', 'manageSshKey']);
    expect(fixture.debugElement.query(By.directive(ApiKeyListComponent))).toBeNull();
    expect(fixture.debugElement.query(By.directive(SshKeyListComponent))).toBeNull();
  });

  it('adds a project SSH key with only its name and public key', () => {
    const { fixture, api } = setup(['viewProject', 'manageProjectApiAndLoginKeys', 'triggerEvaluation']);
    const list = fixture.debugElement.query(By.directive(SshKeyListComponent)).componentInstance as SshKeyListComponent;
    list.openDialog();
    list.formName = 'builder';
    list.formPublicKey = 'ssh-ed25519 AAAA builder@ci';
    list.addKey();
    expect(api.post).toHaveBeenCalledWith(apiPath`projects/acme/ssh-keys`, { name: 'builder', public_key: 'ssh-ed25519 AAAA builder@ci' });
  });

  it('hides project SSH keys while the server has SSH turned off', () => {
    const { fixture } = setup(['viewProject', 'manageProjectApiAndLoginKeys'], { sshEnabled: false });
    expect(fixture.debugElement.query(By.directive(SshKeyListComponent))).toBeNull();
    expect(fixture.debugElement.query(By.directive(ApiKeyListComponent))).not.toBeNull();
  });

});
