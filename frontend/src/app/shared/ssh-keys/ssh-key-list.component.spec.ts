/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { EMPTY, Subject, of, throwError } from 'rxjs';
import { ConfirmRequest, ConfirmService } from '@shared/confirm';
import { vi } from 'vitest';
import { SshKeyListComponent } from './ssh-key-list.component';
import { NotifyService } from '@core/services/notify.service';
import { ApiError } from '@core/services/api.service';
import { SshKeyListRow, SshKeyRequests } from '@core/services/ssh-key-requests';
import { PermissionEntry } from '@core/models';

let notify = { success: vi.fn(), failure: vi.fn() };
const confirm = vi.fn();

const key: SshKeyListRow = {
  id: 'k1',
  name: 'laptop',
  fingerprint: 'SHA256:abc',
  created_at: '2026-10-02T00:00:00',
  last_used_at: null,
};

const entry = (id: string): PermissionEntry => ({ id, mutating: false, permission_explanation: '' });

function setup(
  keys: SshKeyListRow[],
  overrides: Partial<Record<'list' | 'add' | 'delete', unknown>> = {},
  inputs: { permissions?: PermissionEntry[]; selectablePermissionIds?: string[] } = {},
): ComponentFixture<SshKeyListComponent> {
  notify = { success: vi.fn(), failure: vi.fn() };
  confirm.mockReset().mockImplementation((request: ConfirmRequest) => request.action());
  TestBed.configureTestingModule({
    imports: [SshKeyListComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      { provide: NotifyService, useValue: notify },
      { provide: ConfirmService, useValue: { confirm } },
    ],
  });
  const fixture = TestBed.createComponent(SshKeyListComponent);
  fixture.componentRef.setInput('requests', { list: () => of(keys), add: () => of(key), delete: () => of('ok'), ...overrides } as SshKeyRequests);
  for (const [name, value] of Object.entries(inputs)) fixture.componentRef.setInput(name, value);
  fixture.detectChanges();
  return fixture;
}

function buttonsByText(root: HTMLElement, text: string): HTMLButtonElement[] {
  const target = text.toLowerCase();
  return (Array.from(root.querySelectorAll('button')) as HTMLButtonElement[]).filter((el) =>
    (el.textContent ?? '').trim().toLowerCase().includes(target),
  );
}

describe('SshKeyListComponent', () => {
  it('shows a failed load with Try Again instead of No SSH keys', () => {
    const getSshKeys = vi.fn().mockReturnValueOnce(throwError(() => new Error('database is down'))).mockReturnValue(of([key]));
    const fixture = setup([], { list: getSshKeys });
    const root = fixture.nativeElement as HTMLElement;
    expect(root.textContent).toContain('Failed to load SSH keys');
    expect(root.textContent).not.toContain('No SSH keys');
    root.querySelector<HTMLButtonElement>('.gr-load-state__error button')?.click();
    fixture.detectChanges();
    expect(getSshKeys).toHaveBeenCalledTimes(2);
    expect(root.textContent).toContain('laptop');
  });

  it('lists keys with their fingerprint', () => {
    const fixture = setup([key]);
    const text = fixture.nativeElement.textContent;
    expect(text).toContain('laptop');
    expect(text).toContain('SHA256:abc');
  });

  it('sends a user key without permissions and hides the permission picker', () => {
    const add = vi.fn(() => of(key));
    const fixture = setup([], { add });
    const component = fixture.componentInstance;
    component.openDialog();
    fixture.detectChanges();
    expect(document.querySelector('[data-testid="ssh-key-permissions"]')).toBeNull();
    component.formName = 'laptop';
    component.formPublicKey = 'ssh-ed25519 AAAA';
    component.addKey();
    expect(add).toHaveBeenCalledWith({ name: 'laptop', public_key: 'ssh-ed25519 AAAA' });
  });

  it('sends the picked permissions that the caller can grant with a project key', () => {
    const add = vi.fn(() => of(key));
    const permissions = [entry('viewProject'), entry('triggerEvaluation'), entry('manageWorkers')];
    const fixture = setup([], { add }, { permissions, selectablePermissionIds: ['viewProject', 'triggerEvaluation'] });
    const component = fixture.componentInstance;
    component.openDialog();
    fixture.detectChanges();
    expect(document.querySelector('[data-testid="ssh-key-permissions"]')).not.toBeNull();
    component.formName = 'nixpkgs-review-gha';
    component.formPublicKey = 'ssh-ed25519 AAAA';
    component.formPermissions = { viewProject: true, triggerEvaluation: true, manageWorkers: true };
    component.addKey();
    expect(add).toHaveBeenCalledWith({ name: 'nixpkgs-review-gha', public_key: 'ssh-ed25519 AAAA', permissions: ['viewProject', 'triggerEvaluation'] });
  });

  it('asks for a permission before it adds a project key', () => {
    const add = vi.fn(() => of(key));
    const fixture = setup([], { add }, { permissions: [entry('viewProject')] });
    const component = fixture.componentInstance;
    component.openDialog();
    component.formName = 'laptop';
    component.formPublicKey = 'ssh-ed25519 AAAA';
    component.formPermissions = {};
    component.addKey();
    fixture.detectChanges();
    expect(document.querySelector('.gr-dialog')!.textContent).toContain('Select at least one permission.');
    expect(add).not.toHaveBeenCalled();
  });

  it('summarizes the permissions of a project key in its row', () => {
    const fixture = setup([{ ...key, permissions: ['viewProject', 'triggerEvaluation'] }], {}, { permissions: [entry('viewProject')] });
    expect(fixture.nativeElement.textContent).toContain('view project');
  });

  it('asks before deleting a key, naming it, then deletes it by id', () => {
    const deleteSshKey = vi.fn(() => of('SSH key deleted'));
    const fixture = setup([key], { delete: deleteSshKey });
    buttonsByText(fixture.nativeElement, 'delete')[0].click();
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ title: 'Delete SSH key', target: 'laptop' }));
    expect(deleteSshKey).toHaveBeenCalledWith('k1');
    expect(notify.success).toHaveBeenCalledWith('Deleted SSH key');
  });

  it('sends no delete when the confirmation is cancelled', () => {
    const deleteSshKey = vi.fn(() => of('SSH key deleted'));
    const fixture = setup([key], { delete: deleteSshKey });
    confirm.mockImplementation(() => EMPTY);
    buttonsByText(fixture.nativeElement, 'delete')[0].click();
    expect(deleteSshKey).not.toHaveBeenCalled();
  });

  it('keeps a refused key inside the add dialog', () => {
    const fixture = setup([], { add: () => throwError(() => new ApiError('Key already registered', 409)) });
    const component = fixture.componentInstance;
    component.openDialog();
    component.formName = 'laptop';
    component.formPublicKey = 'ssh-ed25519 AAAA';
    component.addKey();
    fixture.detectChanges();
    expect(component.showDialog()).toBe(true);
    expect(document.querySelector('.gr-dialog')?.textContent).toContain('Key already registered');
    expect((fixture.nativeElement as HTMLElement).textContent).not.toContain('Key already registered');
  });

  it('keeps the add dialog open while the key is being added', () => {
    const addSshKey = vi.fn(() => new Subject<string>());
    const fixture = setup([], { add: addSshKey });
    const component = fixture.componentInstance;
    component.openDialog();
    component.formName = 'laptop';
    component.formPublicKey = 'ssh-ed25519 AAAA';
    component.addKey();
    fixture.detectChanges();
    document.querySelector('.gr-dialog')!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }));
    document.querySelector<HTMLElement>('.gr-dialog-backdrop')!.click();
    fixture.detectChanges();
    expect(component.showDialog()).toBe(true);
    expect(document.querySelector('.gr-dialog')?.getAttribute('aria-busy')).toBe('true');
    expect(addSshKey).toHaveBeenCalledTimes(1);
  });

  it('names the missing fields under them and sends nothing', () => {
    const addSshKey = vi.fn(() => of('added'));
    const fixture = setup([], { add: addSshKey });
    fixture.componentInstance.openDialog();
    fixture.detectChanges();
    const dialog = document.querySelector('.gr-dialog')!;
    buttonsByText(dialog.querySelector('.gr-dialog__footer')!, 'add')[0].click();
    fixture.detectChanges();
    expect(dialog.textContent).toContain('Enter a name.');
    expect(dialog.textContent).toContain('Paste a public key.');
    expect(addSshKey).not.toHaveBeenCalled();
  });

  it('refuses text that is no OpenSSH public key, even on Enter', () => {
    const addSshKey = vi.fn(() => of('added'));
    const fixture = setup([], { add: addSshKey });
    const component = fixture.componentInstance;
    component.openDialog();
    component.formName = 'laptop';
    component.formPublicKey = '-----BEGIN OPENSSH PRIVATE KEY-----';
    fixture.detectChanges();
    document.querySelector('#ssh-key-name')!.dispatchEvent(new KeyboardEvent('keyup', { key: 'Enter', bubbles: true }));
    fixture.detectChanges();
    expect(document.querySelector('.gr-dialog')!.textContent).toContain('Paste an OpenSSH public key');
    expect(addSshKey).not.toHaveBeenCalled();
  });

  describe('Add SSH Key dialog', () => {
    async function openDialog(): Promise<ComponentFixture<SshKeyListComponent>> {
      const fixture = setup([]);
      buttonsByText(fixture.nativeElement, 'add ssh key')[0].click();
      fixture.detectChanges();
      await fixture.whenStable();
      return fixture;
    }

    async function type(
      fixture: ComponentFixture<SshKeyListComponent>,
      id: string,
      value: string,
    ): Promise<void> {
      const el = document.getElementById(id) as HTMLInputElement | HTMLTextAreaElement;
      el.value = value;
      el.dispatchEvent(new Event('input'));
      fixture.detectChanges();
      await fixture.whenStable();
    }

    const nameValue = () => (document.getElementById('ssh-key-name') as HTMLInputElement).value;

    it('fills the name from the comment of a pasted key', async () => {
      const fixture = await openDialog();
      await type(fixture, 'ssh-key-public', 'ssh-ed25519 AAAAC3Nza dennis@laptop\n');
      expect(nameValue()).toBe('dennis@laptop');
    });

    it('keeps a name the user typed', async () => {
      const fixture = await openDialog();
      await type(fixture, 'ssh-key-name', 'Work');
      await type(fixture, 'ssh-key-public', 'ssh-ed25519 AAAAC3Nza dennis@laptop');
      expect(nameValue()).toBe('Work');
    });

    it('leaves the name empty for a key without a comment', async () => {
      const fixture = await openDialog();
      await type(fixture, 'ssh-key-public', 'ssh-ed25519 AAAAC3Nza');
      expect(nameValue()).toBe('');
    });

    it('updates an auto-filled name when the key changes', async () => {
      const fixture = await openDialog();
      await type(fixture, 'ssh-key-public', 'ssh-ed25519 AAAAC3Nza dennis@laptop');
      await type(fixture, 'ssh-key-public', 'ssh-ed25519 AAAAC3Nza dennis@desktop');
      expect(nameValue()).toBe('dennis@desktop');
    });
  });
});
