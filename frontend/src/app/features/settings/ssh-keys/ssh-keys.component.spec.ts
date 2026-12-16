/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { of } from 'rxjs';
import { SshKeysComponent } from './ssh-keys.component';
import { UserService } from '@core/services/user.service';
import { ConfigService } from '@core/services/config.service';

function setup() {
  TestBed.configureTestingModule({
    imports: [SshKeysComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      { provide: UserService, useValue: { sshKeys: { list: () => of([{ id: 'k1', name: 'laptop', fingerprint: 'SHA256:abc', created_at: '2026-10-02T00:00:00' }]) } } },
      { provide: ConfigService, useValue: { sshEnabled: true, sshPort: 2222 } },
    ],
  });
  const fixture = TestBed.createComponent(SshKeysComponent);
  fixture.detectChanges();
  return fixture.nativeElement as HTMLElement;
}

describe('SshKeysComponent', () => {
  it('shows the ssh-ng address and the port as ssh config', () => {
    const values = Array.from(setup().querySelectorAll<HTMLInputElement | HTMLTextAreaElement>('input, textarea')).map((el) => el.value);
    expect(values.find((v) => v.startsWith('ssh-ng://'))).toBe(`ssh-ng://<project>@${location.hostname}`);
    expect(values.some((v) => v.includes('Port 2222') && v.includes('User <project>'))).toBe(true);
  });

  it('lists the SSH keys of the signed-in user with an Add SSH Key action', () => {
    const root = setup();
    expect(root.textContent).toContain('laptop');
    expect(root.textContent).toContain('Add SSH Key');
  });
});
