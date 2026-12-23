/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { Observable, of, throwError } from 'rxjs';
import { type Mock, vi } from 'vitest';
import type { UserInfoResponse } from '@core/models';
import { ApiError, ApiService } from '@core/services/api.service';
import { AuthService } from '@core/services/auth.service';
import { NotifyService } from '@core/services/notify.service';
import { environment } from '@environments/environment';
import { releaseLine } from './version';
import { RELEASE_NOTES_SOURCE, WhatsNewService } from './whats-new.service';
import { apiPath } from '@core/services/api-path';

const CURRENT = environment.version;
const LINE = releaseLine(CURRENT);
const NOTES = [
  { version: '1.9', pages: [{ title: 'Old', html: '<p>old</p>' }] },
  { version: '99.0', pages: [{ title: 'Future', html: '<p>future</p>' }] },
  { version: LINE, pages: [{ title: 'Current', html: '<p>current</p>' }] },
];

function setup(lastSeen: string | null, put: Mock<() => Observable<string>> = vi.fn(() => of('Version stored'))) {
  const user = signal<UserInfoResponse | null>(null);
  const notify = { success: vi.fn(), failure: vi.fn() };
  TestBed.configureTestingModule({
    providers: [
      { provide: ApiService, useValue: { put } },
      { provide: AuthService, useValue: { user } },
      { provide: NotifyService, useValue: notify },
      { provide: RELEASE_NOTES_SOURCE, useValue: NOTES },
    ],
  });
  const service = TestBed.inject(WhatsNewService);
  user.set({ id: 'u1', username: 'alice', name: 'Alice', email: 'a@x', superuser: false, last_seen_version: lastSeen, can_create_cache: true });
  TestBed.tick();
  return { service, put, notify };
}

describe('WhatsNewService', () => {
  it('skips the notes once for a new account and remembers the running version', () => {
    const { service, put } = setup(null);
    expect(service.open()).toBe(false);
    expect(put).toHaveBeenCalledWith(apiPath`user/whats-new`, { version: CURRENT });
  });

  it('shows every released note newer than the last seen version, newest first', () => {
    const { service, put } = setup('1.0.0');
    expect(service.open()).toBe(true);
    expect(service.notes().map((n) => n.version)).toEqual([LINE, '1.9']);
    expect(put).not.toHaveBeenCalled();
  });

  it('ignores a patch upgrade within the release line the user already saw', () => {
    const { service } = setup(`${LINE}.0-rc1`);
    expect(service.open()).toBe(false);
  });

  it('remembers the running version once the notes are closed', () => {
    const { service, put } = setup('1.9.4');
    expect(service.notes().map((n) => n.version)).toEqual([LINE]);
    service.close();
    expect(service.open()).toBe(false);
    expect(put).toHaveBeenCalledWith(apiPath`user/whats-new`, { version: CURRENT });
  });

  it('remembers the running version once, even when closed twice in a row', () => {
    const { service, put } = setup('1.9.4');
    service.close();
    service.close();
    expect(put).toHaveBeenCalledOnce();
  });

  it('reports a failed attempt to remember the running version', () => {
    const failure = new ApiError('database is down', 500);
    const { service, notify } = setup('1.9.4', vi.fn(() => throwError(() => failure)));
    service.close();
    expect(notify.failure).toHaveBeenCalledWith("Couldn't mark release notes as read", failure);
  });

  it('stays closed when the user saw the running version and reopens on demand', () => {
    const { service, put } = setup(CURRENT);
    expect(service.open()).toBe(false);
    service.showAll();
    expect(service.notes().map((n) => n.version)).toEqual([LINE, '1.9']);
    service.close();
    expect(put).not.toHaveBeenCalled();
  });
});
