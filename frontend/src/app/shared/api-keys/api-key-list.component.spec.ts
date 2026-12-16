/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { By } from '@angular/platform-browser';
import { EMPTY, Subject, of, throwError } from 'rxjs';
import { ConfirmRequest, ConfirmService } from '@shared/confirm';
import { CreateCacheDialogComponent } from '@shared/forms';
import { ApiError } from '@core/services/api.service';
import { ApiKeyRequests } from '@core/services/api-key-requests';
import { NotifyService } from '@core/services/notify.service';
import { CachesService } from '@core/services/caches.service';
import { ConfigService } from '@core/services/config.service';
import { ApiKeyInfo, ApiKeyPermissionsResponse, CacheResponse, PermissionEntry } from '@core/models';
import { type PermissionTargetOption, toPermissionsSelection } from '@shared/ui';
import { ApiKeyListComponent } from './api-key-list.component';

const unmanagedKey: ApiKeyInfo = {
  id: 'k1',
  name: 'CI key',
  managed: false,
  permissions: ['viewProject'],
  cache_permissions: [],
  projects: [],
  caches: [],
  created_at: '2026-01-01T00:00:00',
  last_used_at: null,
  expires_at: null,
  revoked_at: null,
  allowed_ips: [],
};

const managedKey: ApiKeyInfo = { ...unmanagedKey, id: 'k2', name: 'Nix key', managed: true };

const entry = (id: string, mutating = false): PermissionEntry => ({ id, mutating, permission_explanation: '' });

let notify = { success: vi.fn(), failure: vi.fn() };
const confirm = vi.fn();

interface Setup {
  keys?: ApiKeyInfo[];
  requests?: Partial<ApiKeyRequests>;
  permissions?: Partial<ApiKeyPermissionsResponse>;
  projects?: PermissionTargetOption[] | null;
  caches?: PermissionTargetOption[] | null;
  preselectedCacheName?: string | null;
  allowAllProjectsAndCaches?: boolean;
}

function setup({ keys = [], requests = {}, permissions = {}, projects = [], caches = [], preselectedCacheName = null, allowAllProjectsAndCaches = true }: Setup = {}): ComponentFixture<ApiKeyListComponent> {
  notify = { success: vi.fn(), failure: vi.fn() };
  confirm.mockReset().mockImplementation((request: ConfirmRequest) => request.action());
  TestBed.configureTestingModule({
    imports: [ApiKeyListComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      { provide: NotifyService, useValue: notify },
      { provide: ConfirmService, useValue: { confirm } },
    ],
  });
  TestBed.inject(ConfigService).serveUrl = 'https://ci.example.com';
  const fixture = TestBed.createComponent(ApiKeyListComponent);
  fixture.componentRef.setInput('requests', {
    list: () => of(keys),
    reach: () => of({ projects: [], caches: [], create_project: false }),
    permissions: () => of({ available_permissions: [entry('viewProject'), entry('editTask', true)], availableCache: [entry('viewCache'), entry('readStore'), entry('writeStore', true)], server_wide_permissions: [], ...permissions }),
    ...requests,
  });
  fixture.componentRef.setInput('projects', projects);
  fixture.componentRef.setInput('caches', caches);
  fixture.componentRef.setInput('preselectedCacheName', preselectedCacheName);
  fixture.componentRef.setInput('allowAllProjectsAndCaches', allowAllProjectsAndCaches);
  fixture.detectChanges();
  return fixture;
}

function refresh(fixture: ComponentFixture<ApiKeyListComponent>): void {
  fixture.componentRef.changeDetectorRef.markForCheck();
  fixture.detectChanges();
}

function buttonsByText(root: Element, text: string): HTMLButtonElement[] {
  const target = text.toLowerCase();
  return (Array.from(root.querySelectorAll('button')) as HTMLButtonElement[]).filter(
    (el) => `${el.textContent ?? ''} ${el.getAttribute('aria-label') ?? ''}`.trim().toLowerCase().includes(target),
  );
}

function rowMenuLabels(fixture: ComponentFixture<ApiKeyListComponent>, keyId = 'k1'): string[] {
  return (fixture.componentInstance.rowActionMenus().get(keyId) ?? []).flatMap((item) => (item.label ? [item.label.toLowerCase()] : []));
}

function clickRowAction(fixture: ComponentFixture<ApiKeyListComponent>, text: string): void {
  const root = fixture.nativeElement as HTMLElement;
  const button = buttonsByText(root, text)[0];
  if (button) return button.click();
  buttonsByText(root, 'more actions')[0].click();
  fixture.detectChanges();
  buttonsByText(document.querySelector('[role=menu]')!, text)[0].click();
}

function openCreate(options: Setup = {}) {
  const create = vi.fn(() => of('key'));
  const fixture = setup({ ...options, requests: { create, ...options.requests } });
  const component = fixture.componentInstance;
  component.openCreateDialog();
  component.formName = 'deploy';
  fixture.detectChanges();
  const field = (id: string) => document.querySelector(`#${id}`)!.closest('gr-form-field')!.textContent ?? '';
  const block = (testId: string) => document.querySelector(`[data-testid="${testId}"]`)?.textContent ?? '';
  return { fixture, component, create: (options.requests?.create as typeof create | undefined) ?? create, field, block };
}

const accessFields = { permissions: ['viewProject'], cache_permissions: [], projects: [], caches: [] };

describe('ApiKeyListComponent - loading', () => {
  it('shows a failed load with Try Again instead of No API keys', () => {
    const list = vi.fn().mockReturnValueOnce(throwError(() => new ApiError('database is down', 500))).mockReturnValue(of([unmanagedKey]));
    const fixture = setup({ requests: { list } });
    const root = fixture.nativeElement as HTMLElement;
    expect(root.textContent).toContain('Failed to load API keys');
    expect(root.textContent).not.toContain('No API keys');
    root.querySelector<HTMLButtonElement>('.gr-load-state__error button')?.click();
    fixture.detectChanges();
    expect(list).toHaveBeenCalledTimes(2);
    expect(root.textContent).toContain('CI key');
  });
});

describe('ApiKeyListComponent - rows', () => {
  it('shows usage and Edit on an unmanaged key and keeps the rarer actions in its menu', () => {
    const fixture = setup({ keys: [unmanagedKey] });
    const root = fixture.nativeElement as HTMLElement;
    expect(buttonsByText(root, 'access and usage of ci key').length).toBe(1);
    const editButtons = buttonsByText(root, 'edit');
    expect(editButtons.length).toBe(1);
    expect(editButtons[0].disabled).toBe(false);
    expect(buttonsByText(root, 'more actions for ci key').length).toBe(1);
    expect(rowMenuLabels(fixture)).toEqual(['regenerate', 'revoke', 'delete']);
  });

  it('puts the permissions and the last use on separate lines', () => {
    const lines = (setup({ keys: [unmanagedKey] }).nativeElement as HTMLElement).querySelectorAll('.api-key-meta > div');
    expect(lines).toHaveLength(2);
    expect(lines[1].textContent).toContain('Last used');
  });

  it('names the projects and caches each key reaches', () => {
    const keys: ApiKeyInfo[] = [
      unmanagedKey,
      { ...unmanagedKey, id: 'k3', name: 'web', permissions: [], projects: [{ project: 'web', permissions: ['viewProject'] }], caches: [{ cache: 'main', permissions: ['readStore'] }] },
      { ...unmanagedKey, id: 'k4', name: 'many', permissions: [], cache_permissions: ['readStore'], projects: ['a', 'b', 'c', 'd'].map((project) => ({ project, permissions: ['viewProject'] })) },
      { ...unmanagedKey, id: 'k5', name: 'none', permissions: [] },
    ];
    const fixture = setup({ keys, projects: [{ name: 'web', label: 'Web Shop', grantablePermissionIds: null }] });
    const badges = (name: string) =>
      Array.from(Array.from((fixture.nativeElement as HTMLElement).querySelectorAll('gr-row')).find((row) => row.textContent?.includes(name))!.querySelectorAll('gr-badge')).map((badge) => badge.textContent?.trim());
    expect(badges('CI key')).toEqual(['All Projects']);
    expect(badges('web')).toEqual(['Projects: Web Shop', 'Caches: main']);
    expect(badges('many')).toEqual(['Projects: a, b +2', 'All Caches']);
    expect(badges('none')).toEqual(['No Access']);
    expect(fixture.componentInstance.accessBadgesByKeyId().get('k4')?.[0].title).toBe('Projects: a, b, c, d');
  });

  it('marks an expired key and offers only Delete', () => {
    const fixture = setup({ keys: [{ ...unmanagedKey, expires_at: '2026-01-02 00:00:00' }] });
    const root = fixture.nativeElement as HTMLElement;
    expect(root.textContent).toContain('Expired');
    expect(root.textContent).not.toContain('Expires');
    expect(buttonsByText(root, 'edit').length).toBe(0);
    expect(buttonsByText(root, 'revoke').length).toBe(0);
    expect(buttonsByText(root, 'delete').length).toBe(1);
    expect(buttonsByText(root, 'more actions').length).toBe(0);
  });

  it('shows the expiry date of a key that is still valid', () => {
    const fixture = setup({ keys: [{ ...unmanagedKey, expires_at: '2999-01-01 00:00:00' }] });
    expect((fixture.nativeElement as HTMLElement).textContent).toContain('Expires');
    expect(rowMenuLabels(fixture)).toContain('revoke');
  });

  it('shows a lock and View instead of Edit / Revoke / Delete on a managed key', () => {
    const fixture = setup({ keys: [managedKey] });
    const root = fixture.nativeElement as HTMLElement;
    expect(root.querySelector('app-server-configuration-managed-lock-button')).not.toBeNull();
    expect(buttonsByText(root, 'edit').length).toBe(0);
    const openEditDialog = vi.spyOn(fixture.componentInstance, 'openEditDialog');
    buttonsByText(root, 'view')[0].click();
    expect(openEditDialog).toHaveBeenCalledWith(managedKey);
    expect(buttonsByText(root, 'revoke').length).toBe(0);
    expect(buttonsByText(root, 'delete').length).toBe(0);
    expect(buttonsByText(root, 'more actions').length).toBe(0);
    expect(buttonsByText(root, 'access and usage').length).toBe(1);
  });

  it('counts only the permissions the owner holds on a named project', () => {
    const key = { ...unmanagedKey, permissions: [], projects: [{ project: 'web', permissions: ['viewProject', 'editTask'] }] };
    const fixture = setup({ keys: [key], projects: [{ name: 'web', label: 'Web Shop', grantablePermissionIds: ['viewProject'] }] });
    const meta = (fixture.nativeElement as HTMLElement).querySelector('gr-row [slot="meta"]')?.textContent;
    expect(meta).toContain('view project');
    expect(meta).not.toContain('edit task');
    expect(fixture.componentInstance.describePermissions(key)).toBe('view project');
  });
});

describe('ApiKeyListComponent - create', () => {
  it('refuses to send entries that are not IP addresses or CIDRs', () => {
    const { component, create } = openCreate();
    component.formAllowedIps = '10.0.0.0/8\nci.example.com\n';
    expect(component.invalidIps()).toEqual(['ci.example.com']);
    component.saveKey();
    expect(create).not.toHaveBeenCalled();
    component.formAllowedIps = '10.0.0.0/8\n 2001:db8::/32 ';
    component.saveKey();
    expect(create).toHaveBeenCalledWith({ name: 'deploy', ...accessFields, allowed_ips: ['10.0.0.0/8', '2001:db8::/32'] });
  });

  it('sends the named projects and caches with their permissions', () => {
    const { component, create } = openCreate();
    component.formProjects.set(toPermissionsSelection([], [{ name: 'web', permissions: ['viewProject', 'editTask'] }, { name: 'api', permissions: ['viewProject'] }]));
    component.formCaches.set(toPermissionsSelection(['viewCache'], [{ name: 'main', permissions: ['readStore'] }]));
    component.formExpiresInDays = 30;
    component.saveKey();
    expect(create).toHaveBeenCalledWith({
      name: 'deploy',
      expires_in_days: 30,
      permissions: [],
      cache_permissions: ['viewCache'],
      projects: [{ project: 'web', permissions: ['viewProject', 'editTask'] }, { project: 'api', permissions: ['viewProject'] }],
      caches: [{ cache: 'main', permissions: ['readStore'] }],
      allowed_ips: [],
    });
  });

  it('drops permissions the owner cannot grant on a named project', () => {
    const { component, create } = openCreate({ projects: [{ name: 'web', label: 'Web Shop', grantablePermissionIds: ['viewProject'] }] });
    component.formProjects.set(toPermissionsSelection([], [{ name: 'web', permissions: ['viewProject', 'editTask'] }]));
    component.saveKey();
    expect(create).toHaveBeenCalledWith(expect.objectContaining({ projects: [{ project: 'web', permissions: ['viewProject'] }] }));
  });

  it('shows project, cache and whole-server permissions for a new key', () => {
    const { block } = openCreate({ permissions: { server_wide_permissions: [entry('createProject', true)] } });
    expect(block('key-projects')).toContain('View project');
    expect(block('key-server-permissions')).toContain('Create project');
    expect(block('key-caches')).toContain('Specific');
  });

  it('offers no whole-server permissions to keys bound to named projects and caches', () => {
    const { component, create, block } = openCreate({
      allowAllProjectsAndCaches: false,
      projects: [{ name: 'web', label: 'Web Shop', grantablePermissionIds: null }],
      permissions: { server_wide_permissions: [entry('createProject', true)] },
    });
    component.formProjects.set(toPermissionsSelection([], [{ name: 'web', permissions: ['viewProject'] }]));
    component.formServerPermissions = { createProject: true };
    expect(block('key-server-permissions')).toBe('');
    component.saveKey();
    expect(create).toHaveBeenCalledWith(expect.objectContaining({ permissions: [] }));
  });

  it('offers whole-server permissions only without specific projects or caches', () => {
    const { fixture, component, create, block } = openCreate({ permissions: { server_wide_permissions: [entry('createProject', true)] } });
    component.formServerPermissions = { createProject: true };
    component.formCaches.set(toPermissionsSelection([], [{ name: 'main', permissions: ['readStore'] }]));
    refresh(fixture);
    expect(component.isSpecificModeSelected()).toBe(true);
    expect(block('key-server-permissions')).toBe('');
    component.saveKey();
    expect(create).toHaveBeenCalledWith(expect.objectContaining({ permissions: ['viewProject'] }));

    component.formCaches.set(toPermissionsSelection([], []));
    component.saveKey();
    expect(create).toHaveBeenLastCalledWith(expect.objectContaining({ permissions: ['viewProject', 'createProject'] }));
  });

  it('asks for a project in Specific mode instead of sending a key without one', () => {
    const { fixture, component, create, field } = openCreate();
    component.formProjects.set({ mode: 'specific', all: [], targets: [] });
    component.saveKey();
    refresh(fixture);
    expect(field('key-projects-field')).toContain('Add at least one project.');
    expect(create).not.toHaveBeenCalled();
  });

  it('asks for a cache in Specific mode', () => {
    const { component, create } = openCreate();
    component.formCaches.set({ mode: 'specific', all: [], targets: [] });
    component.saveKey();
    expect(component.cachesError()).toBe('Add at least one cache.');
    expect(create).not.toHaveBeenCalled();
  });

  it('asks for at least one permission', () => {
    const { component, create } = openCreate();
    component.formProjects.set(toPermissionsSelection([], []));
    component.saveKey();
    expect(component.permissionsError()).toBe('Select at least one permission.');
    expect(create).not.toHaveBeenCalled();
  });

  it('asks before Cancel throws away a typed key name', () => {
    const { fixture, component } = openCreate();
    buttonsByText(document.querySelector('[grDialogFooter]')!, 'cancel')[0].click();
    fixture.detectChanges();
    expect(document.querySelector('.gr-dialog__discard')?.textContent).toContain('Discard changes?');
    expect(component.showDialog()).toBe(true);
  });

  it('checks the allowed sources once the field loses focus, not while typing', () => {
    const { fixture, component, field } = openCreate();
    component.formAllowedIps = '10.0.0.0/33';
    refresh(fixture);
    expect(field('key-allowed-ips')).not.toContain('Not an IP address or CIDR');
    document.querySelector('#key-allowed-ips')!.dispatchEvent(new Event('blur'));
    fixture.detectChanges();
    expect(field('key-allowed-ips')).toContain('Not an IP address or CIDR: 10.0.0.0/33');
  });

  it('moves focus to the first invalid field when Create is refused', () => {
    Element.prototype.scrollIntoView = vi.fn();
    const { fixture, component } = openCreate();
    component.formName = ' ';
    buttonsByText(document.querySelector('.gr-dialog__footer')!, 'create')[0].click();
    fixture.detectChanges();
    expect(document.activeElement?.id).toBe('key-name');
  });

  it('shows an empty name under its field and sends nothing', () => {
    const { fixture, component, create, field } = openCreate();
    component.formName = ' ';
    buttonsByText(document.querySelector('.gr-dialog__footer')!, 'create')[0].click();
    fixture.detectChanges();
    expect(field('key-name')).toContain('Enter a name.');
    expect(create).not.toHaveBeenCalled();
  });

  it.each([0, -5, 1.5])('refuses an expiry of %s days before asking the server', (days) => {
    const { fixture, component, create, field } = openCreate();
    component.formExpiresInDays = days;
    refresh(fixture);
    expect(field('key-expires')).toContain('Enter an integer of 1 or higher.');
    component.saveKey();
    expect(create).not.toHaveBeenCalled();
  });

  it('creates the key on Enter in the name field', () => {
    const { create } = openCreate();
    document.querySelector('#key-name')!.dispatchEvent(new KeyboardEvent('keyup', { key: 'Enter', bubbles: true }));
    expect(create).toHaveBeenCalledWith({ name: 'deploy', ...accessFields, allowed_ips: [] });
  });

  it('hides the projects block for keys that cannot reach projects', () => {
    const { block, component, create } = openCreate({ projects: null, caches: [{ name: 'main', label: 'main', grantablePermissionIds: null }] });
    expect(block('key-projects')).toBe('');
    component.formCaches.set(toPermissionsSelection([], [{ name: 'main', permissions: ['readStore'] }]));
    component.saveKey();
    expect(create).toHaveBeenCalledWith(expect.objectContaining({ permissions: [], projects: [], caches: [{ cache: 'main', permissions: ['readStore'] }] }));
  });

  it('starts with the fixed projects and caches of an owner-bound key', () => {
    const fixture = setup({ projects: [], caches: [] });
    fixture.componentRef.setInput('fixedProjectNames', ['web']);
    fixture.componentRef.setInput('fixedCacheNames', ['main']);
    fixture.componentRef.setInput('allowAllProjectsAndCaches', false);
    fixture.componentInstance.openCreateDialog();
    expect(fixture.componentInstance.formProjects()).toEqual({ mode: 'specific', all: [], targets: [{ name: 'web', permissions: ['viewProject'] }] });
    expect(fixture.componentInstance.formCaches()).toEqual({ mode: 'specific', all: [], targets: [{ name: 'main', permissions: ['viewCache', 'readStore'] }] });
  });
});

describe('ApiKeyListComponent - edits', () => {
  it('sends only a changed name', () => {
    const update = vi.fn(() => of(unmanagedKey));
    const component = setup({ keys: [unmanagedKey], requests: { update } }).componentInstance;
    component.openEditDialog(unmanagedKey);
    component.formName = 'CI key 2';
    component.saveKey();
    expect(update).toHaveBeenCalledWith('k1', { name: 'CI key 2' });
  });

  it('loads the named caches of a key and sends the changed rows', () => {
    const cacheKey: ApiKeyInfo = { ...unmanagedKey, permissions: [], caches: [{ cache: 'nix-cache', permissions: ['viewCache', 'readStore'] }] };
    const update = vi.fn(() => of(cacheKey));
    const component = setup({ keys: [cacheKey], requests: { update } }).componentInstance;
    component.openEditDialog(cacheKey);
    expect(component.formProjects().mode).toBe('none');
    expect(component.formCaches()).toEqual({ mode: 'specific', all: [], targets: [{ name: 'nix-cache', permissions: ['viewCache', 'readStore'] }] });
    component.formCaches.update((value) => ({ ...value, targets: [{ name: 'nix-cache', permissions: ['viewCache', 'readStore', 'writeStore'] }] }));
    component.formProjects.set(toPermissionsSelection([], [{ name: 'web', permissions: ['viewProject'] }]));
    component.saveKey();
    expect(update).toHaveBeenCalledWith('k1', {
      projects: [{ project: 'web', permissions: ['viewProject'] }],
      caches: [{ cache: 'nix-cache', permissions: ['viewCache', 'readStore', 'writeStore'] }],
    });
  });

  it('keeps whole-server permissions of a key apart from its project permissions', () => {
    const key: ApiKeyInfo = { ...unmanagedKey, permissions: ['viewProject', 'createProject'], cache_permissions: ['readStore'] };
    const update = vi.fn(() => of(key));
    const component = setup({ keys: [key], requests: { update }, permissions: { server_wide_permissions: [entry('createProject', true)] } }).componentInstance;
    component.openEditDialog(key);
    expect(component.formProjects()).toEqual({ mode: 'all', all: ['viewProject'], targets: [] });
    expect(component.formServerPermissions).toEqual({ createProject: true });
    expect(component.formCaches()).toEqual({ mode: 'all', all: ['readStore'], targets: [] });
    component.formCaches.update((value) => ({ ...value, all: ['readStore', 'writeStore'] }));
    component.saveKey();
    expect(update).toHaveBeenCalledWith('k1', { cache_permissions: ['readStore', 'writeStore'] });
  });

  it('closes without a request when nothing changed, ignoring row order', () => {
    const key: ApiKeyInfo = { ...unmanagedKey, permissions: [], projects: [{ project: 'a', permissions: ['viewProject', 'editTask'] }, { project: 'b', permissions: ['viewProject'] }] };
    const update = vi.fn(() => of(key));
    const component = setup({ keys: [key], requests: { update } }).componentInstance;
    component.openEditDialog(key);
    component.formProjects.update((value) => ({ ...value, targets: [{ name: 'b', permissions: ['viewProject'] }, { name: 'a', permissions: ['editTask', 'viewProject'] }] }));
    component.saveKey();
    expect(update).not.toHaveBeenCalled();
    expect(component.showDialog()).toBe(false);
  });
});

describe('ApiKeyListComponent - create errors', () => {
  it('shows the reason the server gave for refusing the key', () => {
    const reason = 'Permission manageProject exceeds your own permissions';
    const { fixture, component } = openCreate({ requests: { create: () => throwError(() => new ApiError(reason, 403)) } });
    component.saveKey();
    fixture.detectChanges();
    expect(component.errorMessage()).toBe(reason);
    expect(component.showDialog()).toBe(true);
    expect(document.querySelector('.gr-dialog')?.textContent).toContain(reason);
  });

  it('shows a taken key name under the name field until the name changes', () => {
    const reason = 'API key already exists';
    const { fixture, component } = openCreate({ requests: { create: () => throwError(() => new ApiError(reason, 409, 'already_exists')) } });
    component.saveKey();
    fixture.detectChanges();
    expect(component.nameError()).toBe(reason);
    expect(component.errorMessage()).toBeNull();
    component.formName = 'deploy-2';
    expect(component.nameError()).toBeNull();
  });
});

describe('ApiKeyListComponent - dialogs', () => {
  it('keeps the create dialog open and sends one request while creating', () => {
    const create = vi.fn(() => new Subject<string>());
    const { fixture, component } = openCreate({ requests: { create } });
    component.saveKey();
    fixture.detectChanges();
    buttonsByText(document.querySelector('.gr-dialog__footer')!, 'create')[0].click();
    document.querySelector('.gr-dialog')!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }));
    document.querySelector<HTMLElement>('.gr-dialog-backdrop')!.click();
    fixture.detectChanges();
    expect(create).toHaveBeenCalledTimes(1);
    expect(component.showDialog()).toBe(true);
    expect(document.querySelector('.gr-dialog')?.getAttribute('aria-busy')).toBe('true');
  });

  it('closes the new key only through Done', () => {
    const fixture = setup();
    const component = fixture.componentInstance;
    component.showKeyDialog.set(true);
    fixture.detectChanges();
    expect(document.querySelector('.gr-dialog__close')).toBeNull();
    document.querySelector('.gr-dialog')!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }));
    document.querySelector<HTMLElement>('.gr-dialog-backdrop')!.click();
    fixture.detectChanges();
    expect(component.showKeyDialog()).toBe(true);
    buttonsByText(document.querySelector('.gr-dialog__footer')!, 'done')[0].click();
    expect(component.showKeyDialog()).toBe(false);
  });
});

describe('ApiKeyListComponent - row actions', () => {
  it.each([
    { action: 'revoke', title: 'Revoke API key', method: 'revoke', sent: 'k1', toast: 'API key revoked' },
    { action: 'regenerate', title: 'Regenerate API key', method: 'regenerate', sent: 'k1', toast: 'API key regenerated' },
    { action: 'delete', title: 'Delete API key', method: 'delete', sent: unmanagedKey, toast: 'API key deleted' },
  ])('asks before the $action, naming the key', ({ action, title, method, sent, toast }) => {
    const request = vi.fn(() => of('ok'));
    const fixture = setup({ keys: [unmanagedKey], requests: { [method]: request } });
    clickRowAction(fixture, action);
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ title, target: 'CI key' }));
    expect(request).toHaveBeenCalledWith(sent);
    expect(notify.success).toHaveBeenCalledWith(toast);
  });

  it.each([
    { deleted: 'CI key', focused: 'the next key', expected: (root: HTMLElement) => root.querySelector('gr-row button') },
    { deleted: 'Nix key', focused: 'the list', expected: () => null },
  ])('moves focus to $focused after deleting $deleted', async ({ deleted, expected }) => {
    const fixture = setup({ keys: [unmanagedKey, managedKey], requests: { delete: vi.fn(() => of('ok')) } });
    const root = fixture.nativeElement as HTMLElement;
    document.body.appendChild(root);
    onTestFinished(() => root.remove());
    const row = Array.from(root.querySelectorAll('gr-row')).find((candidate) => candidate.textContent?.includes(deleted))!;
    fixture.componentInstance.deleteKey(deleted === unmanagedKey.name ? unmanagedKey : managedKey);
    fixture.detectChanges();
    await fixture.whenStable();
    expect(row.isConnected).toBe(false);
    expect(root.textContent).not.toContain(deleted);
    const target = expected(root);
    if (target) expect(document.activeElement).toBe(target);
  });

  it('shows the new key once in the dialog after confirming Regenerate', () => {
    const fixture = setup({ keys: [unmanagedKey], requests: { regenerate: vi.fn(() => of('GRADnew')) } });
    clickRowAction(fixture, 'regenerate');
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ consequence: expect.stringContaining('Do you really want to regenerate the API Token?') }));
    expect(fixture.componentInstance.createdKeyValue()).toBe('GRADnew');
    expect(fixture.componentInstance.showKeyDialog()).toBe(true);
  });

  it.each(['revoke', 'regenerate', 'delete'])('sends no %s when the confirmation is cancelled', (action) => {
    const revoke = vi.fn(() => of('ok'));
    const regenerate = vi.fn(() => of('ok'));
    const remove = vi.fn(() => of('ok'));
    const fixture = setup({ keys: [unmanagedKey], requests: { revoke, regenerate, delete: remove } });
    confirm.mockImplementation(() => EMPTY);
    clickRowAction(fixture, action);
    expect(revoke).not.toHaveBeenCalled();
    expect(regenerate).not.toHaveBeenCalled();
    expect(remove).not.toHaveBeenCalled();
  });
});

describe('ApiKeyListComponent - caches', () => {
  it('creates a missing cache from the key dialog and returns with it added', () => {
    const fixture = setup();
    fixture.componentRef.setInput('showCreateCacheButton', true);
    const component = fixture.componentInstance;
    const created: string[] = [];
    component.cacheCreated.subscribe((name) => created.push(name));
    component.openCreateDialog();
    component.formName = 'deploy';
    component.createCacheInsteadOfPick();
    fixture.detectChanges();
    expect(component.showDialog()).toBe(false);
    fixture.debugElement.query(By.directive(CreateCacheDialogComponent)).componentInstance.created.emit('fresh');
    expect(component.showDialog()).toBe(true);
    expect(component.formCaches().targets).toEqual([{ name: 'fresh', permissions: ['viewCache', 'readStore'] }]);
    expect(component.formName).toBe('deploy');
    expect(created).toEqual(['fresh']);
  });

  it('opens the create dialog with the preselected cache', () => {
    const component = setup({ preselectedCacheName: 'main' }).componentInstance;
    expect(component.showDialog()).toBe(true);
    expect(component.formProjects().mode).toBe('none');
    expect(component.formCaches()).toEqual({ mode: 'specific', all: [], targets: [{ name: 'main', permissions: ['viewCache', 'readStore'] }] });
    expect(component.formChanges.changed()).toBe(false);
  });

  it('shows the netrc entry, nix.conf lines and install command for a key on one cache', () => {
    const create = vi.fn(() => of('secret-key'));
    const fixture = setup({ requests: { create }, preselectedCacheName: 'main' });
    const getCache = vi.spyOn(TestBed.inject(CachesService), 'getCache').mockReturnValue(of({ name: 'main', public_key: 'main:abc=' } as CacheResponse));
    const component = fixture.componentInstance;
    component.formName = 'laptop';
    component.saveKey();
    fixture.detectChanges();
    expect(create).toHaveBeenCalledWith({ name: 'laptop', permissions: [], cache_permissions: [], projects: [], caches: [{ cache: 'main', permissions: ['viewCache', 'readStore'] }], allowed_ips: [] });
    expect(getCache).toHaveBeenCalledWith('main');
    expect(component.cacheClientSetupTexts()).toEqual({
      netrcCredentialsLine: 'machine ci.example.com login gradient password secret-key',
      nixConfExtraSubstitutersAndTrustedPublicKeysLines: 'extra-substituters = https://ci.example.com/cache/main\nextra-trusted-public-keys = main:abc=',
      installNetrcCommand: expect.stringContaining('--server https://ci.example.com --token secret-key --cache main'),
    });
    expect(document.querySelector<HTMLInputElement>('[data-testid="created-key-netrc"] input')?.value).toBe('machine ci.example.com login gradient password secret-key');
  });

  it('shows no cache setup for a key without a named cache', () => {
    const { component } = openCreate({ requests: { create: () => of('secret-key') } });
    component.saveKey();
    expect(component.cacheClientSetupTexts()).toBeNull();
  });
});

describe('ApiKeyListComponent - key access', () => {
  const reach = {
    projects: [{ name: 'web', display_name: 'Web Shop', permissions: ['viewProject', 'editTask'] }],
    caches: [{ name: 'main', display_name: '', permissions: ['viewCache'] }],
    create_project: true,
  };

  it('lists the projects and caches a key reaches with their permissions, the API base URL and a curl example', () => {
    const reachRequest = vi.fn(() => of(reach));
    const fixture = setup({ keys: [unmanagedKey], requests: { reach: reachRequest } });
    buttonsByText(fixture.nativeElement, 'access')[0].click();
    fixture.detectChanges();
    expect(reachRequest).toHaveBeenCalledWith(unmanagedKey);
    const dialog = document.querySelector('.gr-dialog')!;
    const text = dialog.textContent?.replace(/\s+/g, ' ') ?? '';
    expect(dialog.querySelector('[data-testid="key-reach-projects"]')?.textContent).toContain('Web Shop');
    expect(text).toContain('view project · edit task');
    expect(dialog.querySelector('[data-testid="key-reach-caches"]')?.textContent).toContain('main');
    expect(text).toContain('This key can create projects.');
    const values = Array.from(dialog.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>('input, textarea')).map((field) => field.value);
    expect(values).toContain('https://ci.example.com/api/v1');
    expect(values).toContain('curl -H "Authorization: Bearer $GRADIENT_TOKEN" https://ci.example.com/api/v1/projects');
  });

  it('offers no access dialog when the key owner has no access lookup', () => {
    const fixture = setup({ keys: [unmanagedKey], requests: { reach: undefined } });
    expect(buttonsByText(fixture.nativeElement, 'access')).toEqual([]);
  });

  it('points the curl example at the only named project or cache', () => {
    const component = setup().componentInstance;
    const curl = (path: string) => `curl -H "Authorization: Bearer $GRADIENT_TOKEN" https://ci.example.com/api/v1/${path}`;
    expect(component.buildCurlCommandExampleForKeyScope({ ...unmanagedKey, permissions: [], projects: [{ project: 'web', permissions: ['viewProject'] }] })).toBe(curl('projects/web'));
    expect(component.buildCurlCommandExampleForKeyScope({ ...unmanagedKey, permissions: [], caches: [{ cache: 'main', permissions: ['viewCache'] }] })).toBe(curl('caches/main'));
    expect(component.buildCurlCommandExampleForKeyScope(unmanagedKey)).toBe(curl('projects'));
  });

  it('shows a failed access load with Try Again that asks again', () => {
    const reachRequest = vi.fn().mockReturnValueOnce(throwError(() => new ApiError('database is down', 500))).mockReturnValue(of({ projects: [], caches: [], create_project: false }));
    const fixture = setup({ keys: [unmanagedKey], requests: { reach: reachRequest } });
    fixture.componentInstance.openApiKeyAccessDialog(unmanagedKey);
    fixture.detectChanges();
    expect(document.querySelector('.gr-dialog')?.textContent).toContain('Failed to load key access');
    document.querySelector<HTMLButtonElement>('.gr-dialog .gr-load-state__error button')!.click();
    fixture.detectChanges();
    expect(reachRequest).toHaveBeenCalledTimes(2);
    expect(document.querySelector('.gr-dialog')?.textContent).toContain('This key cannot access private projects or caches.');
  });
});
