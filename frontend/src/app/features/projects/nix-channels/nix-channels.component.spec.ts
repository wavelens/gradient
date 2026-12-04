/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { ActivatedRoute, provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { Observable, of, throwError } from 'rxjs';
import { ConfirmRequest, ConfirmService } from '@shared/confirm';
import { vi } from 'vitest';
import { NixChannelsComponent } from './nix-channels.component';
import { ProjectNixChannelService } from '@core/services/project-nix-channel.service';
import { projectRouteStub } from '@core/resolvers/access-route.testing';
import { AccessState } from '@core/models/access.model';
import { ProjectNixChannelSummary, ProjectResponse } from '@core/models';

const admin: AccessState = { managed: false, canEdit: true, canTrigger: true };
const viewer: AccessState = { managed: false, canEdit: false, canTrigger: false };

const listed: ProjectNixChannelSummary[] = [
  {
    name: 'nixpkgs',
    url: 'https://channels.nixos.org/nixos-unstable',
    tarball_url: 'https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz',
    managed: false,
    created_by: 'alice',
    created_at: '2026-10-01T00:00:00',
  },
  {
    name: 'lab',
    url: 'https://example.com/lab.tar.gz',
    tarball_url: 'https://example.com/lab.tar.gz',
    managed: true,
    created_by: null,
    created_at: '2026-10-02T00:00:00',
  },
];

function buttonIn(root: ParentNode, text: string): HTMLButtonElement | null {
  const target = text.toLowerCase();
  return (Array.from(root.querySelectorAll('button')) as HTMLButtonElement[]).find(
    (el) => (el.textContent ?? '').trim().toLowerCase().includes(target),
  ) ?? null;
}

function rowOf(fixture: ComponentFixture<NixChannelsComponent>, name: string): HTMLElement {
  const rows = Array.from((fixture.nativeElement as HTMLElement).querySelectorAll('gr-row')) as HTMLElement[];
  return rows.find((row) => row.textContent?.includes(name))!;
}

function setup(access: AccessState = admin, project: Partial<ProjectResponse> = { enable_nix_channels: true }) {
  const service = {
    list: vi.fn(() => of<ProjectNixChannelSummary[]>(listed)),
    create: vi.fn(() => of(listed[0])),
    updateChannelUrlByName: vi.fn(() => of(listed[0])),
    remove: vi.fn(() => of(undefined)),
  };
  const confirm = vi.fn((request: ConfirmRequest): Observable<unknown> => request.action());
  TestBed.configureTestingModule({
    imports: [NixChannelsComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      { provide: ActivatedRoute, useFactory: () => projectRouteStub('acme', access, project) },
      { provide: ProjectNixChannelService, useValue: service },
      { provide: ConfirmService, useValue: { confirm } },
    ],
  });
  const fixture = TestBed.createComponent(NixChannelsComponent);
  return { fixture, service, confirm };
}

async function settled(fixture: ComponentFixture<NixChannelsComponent>) {
  fixture.detectChanges();
  await fixture.whenStable();
  fixture.detectChanges();
}

function typeInto(id: string, value: string) {
  const field = document.body.querySelector(`#${id}`) as HTMLInputElement;
  field.value = value;
  field.dispatchEvent(new Event('input'));
}

describe('NixChannelsComponent', () => {
  it('lists channels with their URL and offers changes only for channels outside the state file', async () => {
    const { fixture } = setup();
    await settled(fixture);
    const text = (fixture.nativeElement as HTMLElement).textContent ?? '';
    expect(text).toContain('<nixpkgs>');
    expect(text).toContain('https://channels.nixos.org/nixos-unstable');
    expect(buttonIn(rowOf(fixture, 'nixpkgs'), 'Change URL')).not.toBeNull();
    expect(buttonIn(rowOf(fixture, 'lab'), 'Change URL')).toBeNull();
    expect(buttonIn(rowOf(fixture, 'lab'), 'Delete')).toBeNull();
  });

  it('adds a channel with the typed name and trimmed URL', async () => {
    const { fixture, service } = setup();
    await settled(fixture);
    buttonIn(fixture.nativeElement, 'Add channel')!.click();
    await settled(fixture);
    typeInto('channel-name', 'nixpkgs-stable');
    typeInto('channel-url', ' https://channels.nixos.org/nixos-24.11 ');
    await settled(fixture);
    buttonIn(document.body, 'Save')!.click();
    await settled(fixture);
    expect(service.create).toHaveBeenCalledWith('acme', 'nixpkgs-stable', 'https://channels.nixos.org/nixos-24.11');
    expect(service.list).toHaveBeenCalledTimes(2);
  });

  it('refuses the reserved name self and names starting with a digit before sending', async () => {
    const { fixture, service } = setup();
    await settled(fixture);
    const component = fixture.componentInstance;
    component.startAdd();
    component.url.set('https://example.com/c');
    for (const name of ['self', '1x', 'a b']) {
      component.name.set(name);
      expect(component.canSave()).toBe(false);
    }
    component.name.set('_ok-1');
    expect(component.canSave()).toBe(true);
    expect(service.create).not.toHaveBeenCalled();
  });

  it('changes only the URL of an existing channel', async () => {
    const { fixture, service } = setup();
    await settled(fixture);
    buttonIn(rowOf(fixture, 'nixpkgs'), 'Change URL')!.click();
    await settled(fixture);
    typeInto('channel-url', 'https://example.com/other');
    await settled(fixture);
    buttonIn(document.body, 'Save')!.click();
    expect(service.updateChannelUrlByName).toHaveBeenCalledWith('acme', 'nixpkgs', 'https://example.com/other');
  });

  it('asks before deleting a channel, naming it', async () => {
    const { fixture, service, confirm } = setup();
    await settled(fixture);
    buttonIn(rowOf(fixture, 'nixpkgs'), 'Delete')!.click();
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ title: 'Delete Nix channel', target: 'nixpkgs' }));
    expect(service.remove).toHaveBeenCalledWith('acme', 'nixpkgs');
  });

  it('shows the list read-only with a link to General while the setting is off', async () => {
    const { fixture } = setup(admin, { enable_nix_channels: false });
    await settled(fixture);
    const root = fixture.nativeElement as HTMLElement;
    expect(root.textContent).toContain('Nix channels are off for this project');
    expect(root.querySelector('a[href="/project/acme/settings"]')).not.toBeNull();
    expect(buttonIn(root, 'Add channel')).toBeNull();
    expect(buttonIn(rowOf(fixture, 'nixpkgs'), 'Change URL')).toBeNull();
  });

  it('shows the list without edit controls to a member who can only view', async () => {
    const { fixture } = setup(viewer, { enable_nix_channels: true });
    await settled(fixture);
    const root = fixture.nativeElement as HTMLElement;
    expect(root.textContent).toContain('<nixpkgs>');
    expect(buttonIn(root, 'Add channel')).toBeNull();
  });

  it('shows a refused load as one error without the empty state', async () => {
    const { fixture, service } = setup();
    service.list.mockReturnValue(throwError(() => ({ status: 403, message: 'You do not have permission to perform this action.' })));
    await settled(fixture);
    expect((fixture.nativeElement as HTMLElement).textContent).not.toContain('No Nix channels');
  });
});
