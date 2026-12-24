/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { cacheAccessData } from '@core/resolvers/access-route.testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { EMPTY, NEVER, Observable, of, throwError } from 'rxjs';
import { ApiError } from '@core/services/api.service';
import { UpstreamCachesComponent, probeSummary } from './upstream-caches.component';
import { CachesService } from '@core/services/caches.service';
import { AccessState } from '@core/models/access.model';
import { CacheResponse } from '@core/models';
import { MessageService } from '@gradient/ui/ui';
import { ConfirmRequest, ConfirmService } from '@shared/confirm';

function activatedRouteStub(access: AccessState, cache: Partial<CacheResponse>): ActivatedRoute {
  return {
    snapshot: { paramMap: convertToParamMap({ cache: 'demo' }) },
    data: of({}),
    parent: { data: of(cacheAccessData(access, cache)) },
  } as unknown as ActivatedRoute;
}

const httpUpstream = {
  id: 'u2',
  display_name: 'Upstream B',
  mode: 'ReadOnly' as const,
  upstream_cache_id: null,
  kind: 'http' as const,
  url: 'https://cache.example.org',
  public_key: 'cache.example.org-1:abc',
  http1_only: false,
  never_copy_to_cache: false,
  active: true,
  stored_url_has_user_password_or_query: false,
};

const oneUpstream = [
  {
    id: 'u1',
    display_name: 'Upstream A',
    mode: 'ReadOnly' as const,
    upstream_cache_id: 'cache-1',
    kind: 'internal' as const,
    url: null,
    public_key: null,
    http1_only: false,
    never_copy_to_cache: false,
    active: true,
    stored_url_has_user_password_or_query: false,
  },
];

const protoUpstream = {
  ...httpUpstream,
  id: 'u3',
  display_name: 'Remote',
  mode: 'ReadWrite' as const,
  kind: 'gradientproto',
  url: 'https://gradient.example.com',
  public_key: 'remote.example.org-main:abc=',
  remote_cache: 'main',
};

function findByText(root: HTMLElement, text: string): HTMLElement | null {
  const target = text.toLowerCase();
  return (Array.from(root.querySelectorAll('button')) as HTMLElement[]).find(
    (el) => (el.textContent ?? '').trim().toLowerCase().includes(target),
  ) ?? null;
}

function findIconButton(root: HTMLElement, icon: string): HTMLButtonElement | null {
  return (
    (Array.from(root.querySelectorAll('button')) as HTMLButtonElement[]).find(
      (el) => el.querySelector('.gr-button__icon')?.textContent?.trim() === icon,
    ) ?? null
  );
}

function setup(
  access: AccessState,
  upstreamCaches: unknown[] | (() => Observable<unknown[]>) = oneUpstream,
  updateUpstream: (...args: unknown[]) => unknown = () => of('ok'),
  extra: { removeUpstream?: unknown; confirm?: unknown; cache?: Partial<CacheResponse> } = {},
): ComponentFixture<UpstreamCachesComponent> {
  TestBed.configureTestingModule({
    imports: [UpstreamCachesComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      { provide: ActivatedRoute, useValue: activatedRouteStub(access, extra.cache ?? {}) },
      {
        provide: CachesService,
        useValue: {
          getCache: () => of({ display_name: 'Demo' }),
          getUpstreamCaches: Array.isArray(upstreamCaches) ? () => of(upstreamCaches) : upstreamCaches,
          updateUpstream,
          removeUpstream: extra.removeUpstream ?? vi.fn(() => of('ok')),
          getSubscriptionRequests: () => of([]),
        },
      },
      ...(extra.confirm ? [{ provide: ConfirmService, useValue: { confirm: extra.confirm } }] : []),
    ],
  });
  const fixture = TestBed.createComponent(UpstreamCachesComponent);
  fixture.detectChanges();
  return fixture;
}

describe('UpstreamCachesComponent - badges', () => {
  it('shows the mode for every upstream kind', () => {
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true }, [...oneUpstream, httpUpstream]);
    const rows = Array.from((fixture.nativeElement as HTMLElement).querySelectorAll('gr-row'));
    const badges = rows.map((row) => Array.from(row.querySelectorAll('gr-badge')).map((b) => b.textContent?.trim()));
    expect(badges).toEqual([['Internal', 'Read Only'], ['HTTP', 'Read Only', 'No credentials']]);
  });

  it('marks a never-copy upstream as upstream only', () => {
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true }, [{ ...httpUpstream, never_copy_to_cache: true }]);
    const badges = Array.from((fixture.nativeElement as HTMLElement).querySelectorAll('gr-row gr-badge')).map((b) => b.textContent?.trim());
    expect(badges).toEqual(['HTTP', 'Read Only', 'No credentials', 'Upstream only']);
  });
});

describe('UpstreamCachesComponent - HTTP upstream credential', () => {
  const admin: AccessState = { managed: false, canEdit: true, canTrigger: true };
  const httpUpstreamWithBasicCredential = { ...httpUpstream, id: 'u4', credential_scheme: 'basic' as const };

  function openAddHttpUpstreamDialogWithValidFields() {
    const addHttpUpstream = vi.fn(() => of('ok'));
    const fixture = setup(admin);
    Object.assign(TestBed.inject(CachesService), { addHttpUpstream });
    const component = fixture.componentInstance;
    component.openAddDialog();
    component.switchUpstreamType('http');
    Object.assign(component.upstreamForm, {
      display_name: 'Private',
      url: 'https://private.example.org',
      public_key: 'private.example.org-1:abc=',
    });
    return { fixture, component, addHttpUpstream };
  }

  it('adds an HTTP upstream with a basic credential', () => {
    const { component, addHttpUpstream } = openAddHttpUpstreamDialogWithValidFields();
    Object.assign(component.upstreamForm, { credentialChoice: 'basic', basicAuthUserName: 'alice', password: 'pw' });
    component.addUpstream();
    expect(addHttpUpstream).toHaveBeenCalledWith('demo', expect.objectContaining({
      credential: { scheme: 'basic', user: 'alice', password: 'pw' },
    }));
  });

  it('adds an HTTP upstream with a bearer token', () => {
    const { component, addHttpUpstream } = openAddHttpUpstreamDialogWithValidFields();
    Object.assign(component.upstreamForm, { credentialChoice: 'bearer', bearerToken: 'tok' });
    component.addUpstream();
    expect(addHttpUpstream).toHaveBeenCalledWith('demo', expect.objectContaining({
      credential: { scheme: 'bearer', token: 'tok' },
    }));
  });

  it('adds an HTTP upstream that never copies to the cache', () => {
    const { component, addHttpUpstream } = openAddHttpUpstreamDialogWithValidFields();
    component.upstreamForm.never_copy_to_cache = true;
    component.addUpstream();
    expect(addHttpUpstream).toHaveBeenCalledWith('demo', expect.objectContaining({ never_copy_to_cache: true, credential: undefined }));
  });

  it('turns never copy to cache off and disables it once a credential is chosen', () => {
    const { component } = openAddHttpUpstreamDialogWithValidFields();
    component.upstreamForm.never_copy_to_cache = true;
    component.onCredentialKindChange(component.upstreamForm, 'bearer');
    expect(component.upstreamForm.never_copy_to_cache).toBe(false);
    expect(component.isNeverCopyDisabled(component.upstreamForm)).toBe(true);
  });

  it('sends a changed never copy to cache flag on edit', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const fixture = setup(admin, [httpUpstream], updateUpstream);
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstream);
    component.editForm.never_copy_to_cache = true;
    component.saveUpstream();
    expect(updateUpstream).toHaveBeenCalledWith('demo', 'u2', expect.objectContaining({ never_copy_to_cache: true }));
  });

  it('refuses a credential on an http:// address before asking the server', () => {
    const { fixture, component, addHttpUpstream } = openAddHttpUpstreamDialogWithValidFields();
    Object.assign(component.upstreamForm, { url: 'http://private.example.org', credentialChoice: 'bearer', bearerToken: 'tok' });
    component.addUpstream();
    fixture.detectChanges();
    expect(document.querySelector('.upstream-form')!.textContent).toContain('Credentials need an https:// address.');
    expect(addHttpUpstream).not.toHaveBeenCalled();
  });

  it('keeps the stored credential when the edit leaves it alone', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const fixture = setup(admin, [httpUpstreamWithBasicCredential], updateUpstream);
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstreamWithBasicCredential);
    component.editForm.display_name = 'Renamed';
    component.saveUpstream();
    expect(updateUpstream).toHaveBeenCalledTimes(1);
    expect(updateUpstream.mock.calls[0][2]).not.toHaveProperty('credential');
  });

  it('replaces the stored credential with a bearer token', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const fixture = setup(admin, [httpUpstreamWithBasicCredential], updateUpstream);
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstreamWithBasicCredential);
    Object.assign(component.editForm, { credentialChoice: 'bearer', bearerToken: 'tok' });
    component.saveUpstream();
    expect(updateUpstream).toHaveBeenCalledWith('demo', 'u4', expect.objectContaining({ credential: { scheme: 'bearer', token: 'tok' } }));
  });

  it('removes the stored credential', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const fixture = setup(admin, [httpUpstreamWithBasicCredential], updateUpstream);
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstreamWithBasicCredential);
    component.editForm.credentialChoice = 'none';
    component.saveUpstream();
    expect(updateUpstream).toHaveBeenCalledWith('demo', 'u4', expect.objectContaining({ credential: { scheme: 'none' } }));
  });

  it('asks for the credential again when the edited address names another host', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const fixture = setup(admin, [httpUpstreamWithBasicCredential], updateUpstream);
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstreamWithBasicCredential);
    component.editForm.url = 'https://mirror.example.net';
    component.saveUpstream();
    fixture.detectChanges();
    expect(document.querySelector('.upstream-form')!.textContent).toContain('The address changed to a different host. Re-enter the credential or delete it.');
    expect(updateUpstream).not.toHaveBeenCalled();
  });

  it('never prefills the secret fields of the edit form', () => {
    const fixture = setup(admin, [httpUpstreamWithBasicCredential]);
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstreamWithBasicCredential);
    component.editForm.credentialChoice = 'basic';
    fixture.detectChanges();
    const password = document.querySelector<HTMLInputElement>('#edit-password')!;
    expect(password.type).toBe('password');
    expect(password.value).toBe('');
  });

  it('shows the stored credential kind in the list without the secret', () => {
    const fixture = setup({ managed: false, canEdit: false, canTrigger: false }, [
      httpUpstreamWithBasicCredential,
      { ...httpUpstream, id: 'u5', credential_scheme: 'bearer' as const },
    ]);
    const rows = Array.from((fixture.nativeElement as HTMLElement).querySelectorAll('gr-row'));
    expect(rows[0].textContent).toContain('Basic credentials');
    expect(rows[1].textContent).toContain('Bearer token');
  });

  it('warns on a row whose stored address still holds a user, password or query', () => {
    const fixture = setup(admin, [{ ...httpUpstream, stored_url_has_user_password_or_query: true }]);
    const banner = (fixture.nativeElement as HTMLElement).querySelector('gr-row gr-message-banner');
    expect(banner?.textContent).toContain('Save once to fix the saved address. Enter credentials in Credentials.');
  });

  it('Clear the entered username and password after a successful add.', () => {
    const { component } = openAddHttpUpstreamDialogWithValidFields();
    Object.assign(component.upstreamForm, { credentialChoice: 'basic', basicAuthUserName: 'alice', password: 'pw' });
    component.addUpstream();
    expect(component.upstreamForm).toMatchObject({ basicAuthUserName: '', password: '', bearerToken: '' });
  });

  it('Clear the entered bearer token after a successful edit.', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const fixture = setup(admin, [httpUpstreamWithBasicCredential], updateUpstream);
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstreamWithBasicCredential);
    Object.assign(component.editForm, { credentialChoice: 'bearer', bearerToken: 'tok' });
    component.saveUpstream();
    expect(updateUpstream).toHaveBeenCalledTimes(1);
    expect(component.editForm).toMatchObject({ basicAuthUserName: '', password: '', bearerToken: '' });
  });

  it('Clear the entered password on cancel of the add dialog.', () => {
    const { fixture, component } = openAddHttpUpstreamDialogWithValidFields();
    Object.assign(component.upstreamForm, { credentialChoice: 'basic', basicAuthUserName: 'alice', password: 'pw' });
    fixture.detectChanges();
    const addUpstreamCacheDialogCancelButton = Array.from(document.querySelectorAll<HTMLButtonElement>('button')).find(
      (button) => button.textContent?.trim() === 'Cancel',
    )!;
    addUpstreamCacheDialogCancelButton.click();
    expect(component.showAddDialog()).toBe(false);
    expect(component.upstreamForm).toMatchObject({ basicAuthUserName: '', password: '', bearerToken: '' });
  });

  it('Clear the entered password when the credential choice is no longer basic.', () => {
    const { fixture, component } = openAddHttpUpstreamDialogWithValidFields();
    Object.assign(component.upstreamForm, { credentialChoice: 'basic', basicAuthUserName: 'alice', password: 'pw' });
    fixture.detectChanges();
    const bearerTokenCredentialOptionElement = Array.from(document.querySelectorAll<HTMLElement>('.upstream-form gr-tab-switch button')).find(
      (tab) => tab.textContent?.trim() === 'Bearer token',
    )!;
    bearerTokenCredentialOptionElement.click();
    expect(component.upstreamForm).toMatchObject({ credentialChoice: 'bearer', basicAuthUserName: '', password: '' });
  });

  it('offers no credential for an upstream that is another Gradient cache', () => {
    const fixture = setup(admin);
    const component = fixture.componentInstance;
    component.openAddDialog();
    component.upstreamForm.credentialChoice = 'basic';
    component.switchUpstreamType('gradient_proto');
    fixture.detectChanges();
    expect(document.querySelector('#up-basic-user')).toBeNull();
    expect(document.querySelector('.upstream-form')!.textContent).not.toContain('Credentials');
  });
});

describe('UpstreamCachesComponent - loading', () => {
  it('shows a failed load with Try Again instead of No upstream caches', () => {
    const load = vi.fn()
      .mockReturnValueOnce(throwError(() => new ApiError('database is down', 500)))
      .mockReturnValue(of(oneUpstream));
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true }, load);
    const root = fixture.nativeElement as HTMLElement;
    expect(root.textContent).toContain('Failed to load upstream caches');
    expect(root.textContent).not.toContain('No upstream caches');
    root.querySelector<HTMLButtonElement>('.gr-load-state__error button')?.click();
    fixture.detectChanges();
    expect(load).toHaveBeenCalledTimes(2);
    expect(root.textContent).toContain('Upstream A');
  });
});

describe('UpstreamCachesComponent - access gating', () => {
  it('renders the upstream cache list under read-only access', () => {
    const fixture = setup({ managed: false, canEdit: false, canTrigger: false });
    expect(fixture.nativeElement.textContent).toContain('Upstream A');
  });

  it('hides Add Upstream Cache, Edit, Delete under read-only access', () => {
    const fixture = setup({ managed: false, canEdit: false, canTrigger: false });
    expect(findByText(fixture.nativeElement, 'add upstream cache')).toBeNull();
    expect(findIconButton(fixture.nativeElement, 'edit')).toBeNull();
    expect(findIconButton(fixture.nativeElement, 'delete')).toBeNull();
  });

  it('hides Add / Edit / Delete under state-managed access and says why in the title chip', () => {
    const fixture = setup({ managed: true, canEdit: true, canTrigger: true });
    const root = fixture.nativeElement as HTMLElement;
    expect(root.querySelector('app-settings-access-state-badge')?.textContent).toContain('come from the server configuration');
    expect(findByText(root, 'add upstream cache')).toBeNull();
    expect(findIconButton(root, 'edit')).toBeNull();
    expect(findIconButton(root, 'delete')).toBeNull();
  });

  it('renders Add / Edit / Delete enabled under full access', () => {
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true });
    const addBtn = findByText(fixture.nativeElement, 'add upstream cache') as HTMLButtonElement | null;
    expect(addBtn).not.toBeNull();
    expect(addBtn!.disabled).toBe(false);
  });
});

describe('UpstreamCachesComponent - protocol test', () => {
  it('offers Test only for external upstreams', () => {
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true });
    expect(findByText(fixture.nativeElement, 'test')).toBeNull();
  });

  it('offers Test for a Gradient Proto upstream', () => {
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true }, [protoUpstream]);
    expect(findByText(fixture.nativeElement, 'test')).not.toBeNull();
  });

  it('keeps Test usable on a state-managed cache, since a test changes nothing', () => {
    const fixture = setup({ managed: true, canEdit: true, canTrigger: true }, [httpUpstream]);
    const testBtn = findByText(fixture.nativeElement, 'test') as HTMLButtonElement | null;
    expect(testBtn).not.toBeNull();
    expect(testBtn!.disabled).toBe(false);
  });

  it('summarises a failed protocol by its error, else its status', () => {
    expect(probeSummary({ ok: true, status: 200, latency_ms: 12, error: null })).toBe('ok (12 ms)');
    expect(probeSummary({ ok: false, status: null, latency_ms: 3, error: 'connection reset' }))
      .toBe('failed - connection reset');
    expect(probeSummary({ ok: false, status: 404, latency_ms: 3, error: null })).toBe('failed - status 404');
  });
});

describe('UpstreamCachesComponent - HTTP/1.1 only', () => {
  it('saves HTTP/1.1 only from the edit form of an HTTP upstream cache', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true }, [httpUpstream], updateUpstream);
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstream);
    component.editForm.http1_only = true;
    component.saveUpstream();
    expect(updateUpstream).toHaveBeenCalledWith('demo', 'u2', expect.objectContaining({ http1_only: true }));
  });
});

describe('UpstreamCachesComponent - field checks', () => {
  const admin: AccessState = { managed: false, canEdit: true, canTrigger: true };
  const fieldText = (id: string) => document.querySelector(`#${id}`)!.closest('gr-form-field')!.textContent ?? '';

  it('edits server URL, remote cache, public key and mode of a Gradient Proto upstream', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const fixture = setup(admin, [protoUpstream], updateUpstream);
    const component = fixture.componentInstance;
    expect(fixture.nativeElement.textContent).toContain('Gradient Proto');
    component.openEditDialog(protoUpstream);
    fixture.detectChanges();
    expect(document.querySelector<HTMLInputElement>('#edit-gp-pubkey')).not.toBeNull();
    expect(document.querySelector('#edit-mode')).not.toBeNull();
    expect(document.querySelector('#edit-gp-url')).not.toBeNull();
    expect(component.editForm).toMatchObject({ url: 'https://gradient.example.com', remote_cache: 'main' });
    component.editForm.mode = 'ReadOnly';
    component.editForm.remote_cache = 'other';
    component.editForm.public_key = ' ';
    component.saveUpstream();
    expect(updateUpstream).not.toHaveBeenCalled();
    component.editForm.public_key = 'remote.example.org-other:abc=';
    component.saveUpstream();
    expect(updateUpstream).toHaveBeenCalledWith('demo', 'u3', {
      display_name: 'Remote',
      mode: 'ReadOnly',
      url: 'https://gradient.example.com',
      remote_cache: 'other',
      public_key: 'remote.example.org-other:abc=',
    });
  });

  it('replaces the API key of a Gradient Proto upstream', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const withKey = { ...protoUpstream, credential_scheme: 'bearer' as const };
    const fixture = setup(admin, [withKey], updateUpstream);
    const component = fixture.componentInstance;
    component.openEditDialog(withKey);
    expect(component.getApiKeyChoiceTabOptions().map((o) => o.label)).toEqual(['Keep', 'Replace', 'Delete']);
    component.onCredentialKindChange(component.editForm, 'bearer');
    component.saveUpstream();
    expect(updateUpstream).not.toHaveBeenCalled();
    expect(component.editErrors().bearerToken).toBe('Enter the API key.');
    component.editForm.bearerToken = 'new-key';
    component.saveUpstream();
    expect(updateUpstream).toHaveBeenCalledWith('demo', 'u3', expect.objectContaining({ credential: { scheme: 'bearer', token: 'new-key' } }));
  });

  it('asks for the API key again when the Gradient Proto server moves to another host', () => {
    const withKey = { ...protoUpstream, credential_scheme: 'bearer' as const };
    const fixture = setup(admin, [withKey]);
    const component = fixture.componentInstance;
    component.openEditDialog(withKey);
    component.editForm.url = 'https://elsewhere.example.com';
    expect(component.editErrors().credentialChoice).toBe('The address changed to a different host. Re-enter the API key or delete it.');
  });

  it('shows an emptied URL under its field and sends nothing', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const fixture = setup(admin, [httpUpstream], updateUpstream);
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstream);
    component.editForm.url = '';
    fixture.detectChanges();
    findByText(document.querySelector('.gr-dialog__footer')!, 'save')!.click();
    fixture.detectChanges();
    expect(fieldText('edit-url')).toContain('Enter the cache URL.');
    expect(updateUpstream).not.toHaveBeenCalled();
  });

  it('refuses a public key without a name before asking the server', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const fixture = setup(admin, [httpUpstream], updateUpstream);
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstream);
    component.editForm.public_key = '6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=';
    fixture.detectChanges();
    expect(fieldText('edit-pubkey')).toContain('name:key');
    document.querySelector('#edit-pubkey')!.dispatchEvent(new KeyboardEvent('keyup', { key: 'Enter', bubbles: true }));
    expect(updateUpstream).not.toHaveBeenCalled();
  });

  it('starts a new upstream as Read Only and switches the type with the shared tab switch', () => {
    const fixture = setup(admin);
    const component = fixture.componentInstance;
    component.openAddDialog();
    fixture.detectChanges();
    expect(component.upstreamForm.mode).toBe('ReadOnly');
    const tabs = Array.from(document.querySelectorAll<HTMLButtonElement>('gr-tab-switch button'));
    tabs.find((tab) => tab.textContent?.includes('HTTP'))!.click();
    fixture.detectChanges();
    expect(component.upstreamType).toBe('http');
  });

  it('clears the failed attempt when the type changes', () => {
    const fixture = setup(admin);
    const component = fixture.componentInstance;
    component.openAddDialog();
    component.switchUpstreamType('http');
    component.addUpstream();
    component.addError.set('Failed to add upstream cache.');
    fixture.detectChanges();
    expect(fieldText('up-url')).toContain('Enter the cache URL.');
    component.switchUpstreamType('gradient_proto');
    component.switchUpstreamType('http');
    fixture.detectChanges();
    expect(component.addError()).toBeNull();
    expect(fieldText('up-url')).not.toContain('Enter the cache URL.');
  });

  it('names every missing field of a new HTTP upstream and adds nothing', () => {
    const addHttpUpstream = vi.fn(() => of('ok'));
    const fixture = setup(admin);
    Object.assign(TestBed.inject(CachesService), { addHttpUpstream });
    const component = fixture.componentInstance;
    component.openAddDialog();
    component.upstreamType = 'http';
    fixture.detectChanges();
    findByText(document.querySelector('.gr-dialog__footer')!, 'add')!.click();
    fixture.detectChanges();
    expect(fieldText('up-display-name')).toContain('Enter a display name.');
    expect(fieldText('up-url')).toContain('Enter the cache URL.');
    expect(fieldText('up-pubkey')).toContain('Enter the public key.');
    expect(addHttpUpstream).not.toHaveBeenCalled();
  });
});

describe('UpstreamCachesComponent - activation', () => {
  it('deactivates an active upstream cache without touching its other settings', () => {
    const updateUpstream = vi.fn().mockReturnValue(of('ok'));
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true }, oneUpstream, updateUpstream);
    (findByText(fixture.nativeElement, 'deactivate') as HTMLButtonElement).click();
    expect(updateUpstream).toHaveBeenCalledWith('demo', 'u1', { active: false });
  });

  it('keeps Deactivate usable on a state-managed cache, since state restores it on restart', () => {
    const fixture = setup({ managed: true, canEdit: true, canTrigger: true });
    const toggle = findByText(fixture.nativeElement, 'deactivate') as HTMLButtonElement | null;
    expect(toggle).not.toBeNull();
    expect(toggle!.disabled).toBe(false);
  });

  it('marks an inactive upstream cache and offers Activate', () => {
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true }, [{ ...httpUpstream, active: false }]);
    expect(fixture.nativeElement.textContent).toContain('Inactive');
    expect(findByText(fixture.nativeElement, 'deactivate')).toBeNull();
    expect(findByText(fixture.nativeElement, 'activate')).not.toBeNull();
  });
});

describe('UpstreamCachesComponent - write failures', () => {
  const admin: AccessState = { managed: false, canEdit: true, canTrigger: true };

  it('shows a failed deactivate as an error toast with the server reason', () => {
    const fixture = setup(admin, oneUpstream, () => throwError(() => new ApiError('Upstream is locked', 409)));
    (findByText(fixture.nativeElement, 'deactivate') as HTMLButtonElement).click();
    expect(TestBed.inject(MessageService).messages()).toContainEqual(
      expect.objectContaining({ severity: 'error', summary: 'Upstream cache deactivation failed', detail: 'Upstream is locked' }),
    );
    expect(fixture.componentInstance.togglingUpstreamId()).toBeNull();
  });

  it('keeps a failed save inside the open Edit dialog', () => {
    const fixture = setup(admin, [httpUpstream], () => throwError(() => new ApiError('Public key is malformed', 400)));
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstream);
    fixture.detectChanges();
    component.saveUpstream();
    fixture.detectChanges();
    expect(document.querySelector('.gr-dialog gr-message-banner')?.textContent).toContain('Public key is malformed');
    expect(component.showEditDialog()).toBe(true);
    expect(component.savingUpstream()).toBe(false);
  });

  it('keeps the Edit dialog open while the save runs', () => {
    const updateUpstream = vi.fn(() => NEVER);
    const fixture = setup(admin, [httpUpstream], updateUpstream);
    const component = fixture.componentInstance;
    component.openEditDialog(httpUpstream);
    fixture.detectChanges();
    const dialog = document.querySelector('.gr-dialog') as HTMLElement;
    findByText(dialog, 'save')!.click();
    fixture.detectChanges();
    findByText(dialog, 'save')!.click();
    dialog.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }));
    (document.querySelector('.gr-dialog-backdrop') as HTMLElement).click();
    fixture.detectChanges();
    expect(updateUpstream).toHaveBeenCalledTimes(1);
    expect(component.showEditDialog()).toBe(true);
    expect(dialog.getAttribute('aria-busy')).toBe('true');
  });
});

describe('UpstreamCachesComponent - connection test', () => {
  const probe = (ok: boolean) => ({ ok, status: ok ? 200 : null, latency_ms: 5, error: ok ? null : 'protocol error' });

  it.each([
    [false, true],
    [true, false],
  ])('shows the result in the tested row and suggests HTTP/1.1 only when only HTTP/1.1 works (already on: %s)', (http1Only, hinted) => {
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true }, [{ ...httpUpstream, http1_only: http1Only }]);
    Object.assign(TestBed.inject(CachesService), { testUpstream: () => of({ kind: 'http', ok: true, message: 'Reachable over HTTP/1.1 only.', http1: probe(true), http2: probe(false) }) });
    fixture.componentInstance.testUpstream({ ...httpUpstream, http1_only: http1Only });
    fixture.detectChanges();
    const result = (fixture.nativeElement as HTMLElement).querySelector('gr-row .connection-test-result')!;
    expect(result.textContent).toContain('Reachable over HTTP/1.1 only.');
    expect(result.classList).not.toContain('failed');
    expect(result.textContent?.includes('Turn on "HTTP/1.1 only" in Edit.')).toBe(hinted);
    expect(TestBed.inject(MessageService).messages()).toEqual([]);
  });

  it('marks an unreachable upstream as failed in its row', () => {
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true }, [httpUpstream]);
    Object.assign(TestBed.inject(CachesService), { testUpstream: () => of({ kind: 'http', ok: false, message: 'Unreachable over HTTP/1.1 and HTTP/2.', http1: probe(false), http2: probe(false) }) });
    fixture.componentInstance.testUpstream(httpUpstream);
    fixture.detectChanges();
    const result = (fixture.nativeElement as HTMLElement).querySelector('gr-row .connection-test-result')!;
    expect(result.classList).toContain('failed');
    expect(result.textContent).toContain('HTTP/1.1: failed - protocol error');
  });

  it('shows the handshake result of a Gradient Proto upstream', () => {
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true }, [protoUpstream]);
    Object.assign(TestBed.inject(CachesService), {
      testUpstream: () => of({ kind: 'gradient_proto', ok: false, message: 'Unreachable over the Gradient protocol.', websocket_handshake: probe(false) }),
    });
    fixture.componentInstance.testUpstream(protoUpstream);
    fixture.detectChanges();
    const result = (fixture.nativeElement as HTMLElement).querySelector('gr-row .connection-test-result')!;
    expect(result.classList).toContain('failed');
    expect(result.textContent).toContain('Handshake: failed - protocol error');
  });
});

describe('UpstreamCachesComponent - Gradient cache detection', () => {
  const admin: AccessState = { managed: false, canEdit: true, canTrigger: true };

  function openHttpForm(detected: { url?: string | null; remote_cache?: string | null }) {
    const testGradientUpstream = vi.fn(() => of(detected));
    const fixture = setup(admin);
    Object.assign(TestBed.inject(CachesService), { testGradientUpstream });
    const component = fixture.componentInstance;
    component.openAddDialog();
    component.switchUpstreamType('http');
    component.upstreamForm.display_name = 'Remote';
    component.upstreamForm.url = 'https://gradient.example.com/cache/main';
    component.checkGradientCache();
    fixture.detectChanges();
    return { fixture, component, testGradientUpstream };
  }

  it('offers to switch a Gradient cache address to Gradient Proto and prefills its fields', () => {
    const { fixture, component, testGradientUpstream } = openHttpForm({ url: 'https://gradient.example.com', remote_cache: 'main' });
    expect(testGradientUpstream).toHaveBeenCalledWith('demo', 'https://gradient.example.com/cache/main');
    const banner = document.querySelector('[data-testid="upstream-detected-gradient-cache"]');
    expect(banner).not.toBeNull();
    (findByText(banner as HTMLElement, 'switch to gradient proto') as HTMLButtonElement).click();
    fixture.detectChanges();
    expect(component.upstreamType).toBe('gradient_proto');
    expect(component.upstreamForm).toMatchObject({ display_name: 'Remote', url: 'https://gradient.example.com', remote_cache: 'main' });
    expect(document.querySelector('[data-testid="upstream-detected-gradient-cache"]')).toBeNull();
  });

  it('stays quiet for an address that is no Gradient cache', () => {
    openHttpForm({});
    expect(document.querySelector('[data-testid="upstream-detected-gradient-cache"]')).toBeNull();
  });
});

describe('UpstreamCachesComponent - removal', () => {
  const admin: AccessState = { managed: false, canEdit: true, canTrigger: true };

  it('asks before removing and names the upstream cache', () => {
    const removeUpstream = vi.fn(() => of('ok'));
    const confirm = vi.fn((request: ConfirmRequest) => request.action());
    const fixture = setup(admin, oneUpstream, undefined, { removeUpstream, confirm });
    findIconButton(fixture.nativeElement, 'delete')!.click();
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ title: 'Delete upstream cache', target: 'Upstream A', confirmLabel: 'Delete' }));
    expect(removeUpstream).toHaveBeenCalledWith('demo', 'u1');
    expect(TestBed.inject(MessageService).messages()).toContainEqual(
      expect.objectContaining({ severity: 'success', summary: 'Upstream cache deleted' }),
    );
  });

  it('sends nothing when the removal is cancelled', () => {
    const removeUpstream = vi.fn(() => of('ok'));
    const fixture = setup(admin, oneUpstream, undefined, { removeUpstream, confirm: vi.fn(() => EMPTY) });
    findIconButton(fixture.nativeElement, 'delete')!.click();
    expect(removeUpstream).not.toHaveBeenCalled();
  });
});

describe('UpstreamCachesComponent - logins of a public cache', () => {
  const admin: AccessState = { managed: false, canEdit: true, canTrigger: true };
  const reader: AccessState = { managed: false, canEdit: false, canTrigger: false };
  const publicCache = { public: true, active: true, pull_through: true };
  const withLogin = { ...httpUpstream, credential_scheme: 'bearer' };
  const warnings = () => document.querySelectorAll('[data-testid="login-bypass-warning"]').length;

  it.each([
    ['an admin', admin, publicCache, withLogin, 1],
    ['a reader', reader, publicCache, withLogin, 1],
    ['an upstream cache without a login', admin, publicCache, { ...httpUpstream, credential_scheme: null }, 0],
    ['a switched off upstream cache', admin, publicCache, { ...withLogin, active: false }, 0],
    ['a private cache', admin, { ...publicCache, public: false }, withLogin, 0],
    ['a cache without pull-through', admin, { ...publicCache, pull_through: false }, withLogin, 0],
  ] as const)('counts the row warnings for %s', async (_, access, cache, upstreamCache, expected) => {
    const fixture = setup(access, [upstreamCache], undefined, { cache });
    await fixture.whenStable();
    fixture.detectChanges();
    expect(warnings()).toBe(expected);
  });

  it('warns in the form as soon as a login is chosen', async () => {
    const fixture = setup(admin, [], undefined, { cache: publicCache });
    const component = fixture.componentInstance;
    component.showAddDialog.set(true);
    component.upstreamType = 'http';
    fixture.changeDetectorRef.markForCheck();
    fixture.detectChanges();
    await fixture.whenStable();
    expect(warnings()).toBe(0);
    component.upstreamForm.credentialChoice = 'bearer';
    fixture.changeDetectorRef.markForCheck();
    fixture.detectChanges();
    await fixture.whenStable();
    expect(warnings()).toBe(1);
  });
});
