/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, provideRouter } from '@angular/router';
import { By } from '@angular/platform-browser';
import { Observable, Subject, of } from 'rxjs';
import type { Permission } from '@core/models';
import { projectRouteStub } from '@core/resolvers/access-route.testing';
import { ApiError, ApiService } from '@core/services/api.service';
import { AuthService } from '@core/services/auth.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { ConfigService } from '@core/services/config.service';
import { ApiKeyListComponent } from '@shared/api-keys/api-key-list.component';
import { SshKeyListComponent } from '@shared/ssh-keys/ssh-key-list.component';
import { ProjectKeysComponent } from './project-keys.component';

const projectPermissions = [{ id: 'viewProject', mutating: false, permission_explanation: '' }, { id: 'triggerEvaluation', mutating: true, permission_explanation: '' }];
const catalog = {
  available_permissions: projectPermissions,
  availableCache: [{ id: 'viewCache', mutating: false, permission_explanation: '' }],
  server_wide_permissions: [{ id: 'createProject', mutating: true, permission_explanation: '' }],
};
const subscribedCaches = [
  { name: 'main', display_name: 'Main Cache', status: 'active' },
  { name: 'waiting', display_name: '', status: 'pending' },
];

function setup(permissions: Permission[], { sshEnabled = true, roles = of({ roles: [], available_permissions: projectPermissions }) as Observable<unknown> } = {}) {
  const responses: Record<string, Observable<unknown>> = {
    'user/keys/permissions': of(catalog),
    'projects/acme/subscribe': of(subscribedCaches),
    'projects/acme/roles': roles,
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
    const { fixture, api } = setup(['viewProject', 'manageProjectApiKeys', 'triggerEvaluation']);
    const list = fixture.debugElement.query(By.directive(ApiKeyListComponent)).componentInstance as ApiKeyListComponent;
    expect(api.get).toHaveBeenCalledWith('projects/acme/api-keys');
    expect(list.projects()).toEqual([{ name: 'acme', label: 'Acme', grantablePermissionIds: ['viewProject', 'manageProjectApiKeys', 'triggerEvaluation'] }]);
    expect(list.fixedProjectNames()).toEqual(['acme']);
    expect(list.caches()).toEqual([{ name: 'main', label: 'Main Cache', grantablePermissionIds: null }]);
    expect(list.allowAllProjectsAndCaches()).toBe(false);
    expect(list.serverWidePermissions()).toEqual([]);
    expect(list.requests().reach).toBeUndefined();
    expect(fixture.debugElement.query(By.directive(SshKeyListComponent))).toBeNull();
  });

  it('adds a project SSH key with its name, public key and permissions', () => {
    const { fixture, api } = setup(['viewProject', 'manageSshKey', 'triggerEvaluation']);
    expect(fixture.debugElement.query(By.directive(ApiKeyListComponent))).toBeNull();
    expect(api.get).not.toHaveBeenCalledWith('projects/acme/subscribe');
    const list = fixture.debugElement.query(By.directive(SshKeyListComponent)).componentInstance as SshKeyListComponent;
    expect(list.permissions()).toEqual(projectPermissions);
    list.openDialog();
    list.formName = 'builder';
    list.formPublicKey = 'ssh-ed25519 AAAA builder@ci';
    list.formPermissions = { viewProject: true, triggerEvaluation: true };
    list.addKey();
    expect(api.post).toHaveBeenCalledWith('projects/acme/ssh-keys', {
      name: 'builder',
      public_key: 'ssh-ed25519 AAAA builder@ci',
      permissions: ['viewProject', 'triggerEvaluation'],
    });
  });

  it('hides project SSH keys while the server has SSH turned off', () => {
    const { fixture } = setup(['viewProject', 'manageSshKey'], { sshEnabled: false });
    expect(fixture.debugElement.query(By.directive(SshKeyListComponent))).toBeNull();
    expect((fixture.nativeElement as HTMLElement).querySelector('gr-load-state')).not.toBeNull();
  });

  it('offers project SSH keys only after the permission list arrived, with a retry on failure', () => {
    const roles = new Subject<unknown>();
    const { fixture, api } = setup(['viewProject', 'manageSshKey'], { roles });
    const section = () => (fixture.nativeElement as HTMLElement).querySelector('[data-testid="project-ssh-keys"]')!;
    expect(fixture.debugElement.query(By.directive(SshKeyListComponent))).toBeNull();
    expect(section().querySelector('gr-load-state')?.getAttribute('aria-busy')).toBe('true');
    roles.error(new ApiError('database is down', 500));
    fixture.detectChanges();
    expect(section().textContent).toContain('database is down');
    api.get.mockImplementation((path: string) => (path === 'projects/acme/roles' ? of({ roles: [], available_permissions: projectPermissions }) : of([])));
    section().querySelector<HTMLButtonElement>('.gr-load-state__error button')!.click();
    fixture.detectChanges();
    expect(fixture.debugElement.query(By.directive(SshKeyListComponent))).not.toBeNull();
  });
});
