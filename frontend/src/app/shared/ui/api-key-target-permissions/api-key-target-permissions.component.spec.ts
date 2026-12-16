/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import {
  ApiKeyTargetPermissionsComponent,
  type PermissionsSelection,
  type PermissionTargetOption,
  toPermissionsSelection,
} from './api-key-target-permissions.component';

@Component({
  standalone: true,
  imports: [ApiKeyTargetPermissionsComponent],
  template: `
    <app-api-key-target-permissions
      label="Projects"
      [permissions]="permissions"
      [options]="options()"
      [allowAll]="allowAll()"
      [lockedTargets]="locked()"
      [checkedPermissionIds]="['viewProject']"
      [(selection)]="selection"
    />
  `,
})
class Host {
  permissions = [
    { id: 'viewProject', mutating: false, permission_explanation: 'See the project.' },
    { id: 'editTask', mutating: true, permission_explanation: 'Change a task.' },
  ];
  options = signal<PermissionTargetOption[]>([
    { name: 'web', label: 'Web Shop', grantablePermissionIds: null },
    { name: 'api', label: 'api', grantablePermissionIds: ['editTask'] },
  ]);
  allowAll = signal(true);
  locked = signal<string[]>([]);
  selection = signal<PermissionsSelection>({ mode: 'none', all: [], targets: [] });
}

function render(selection?: PermissionsSelection, configure?: (host: Host) => void) {
  const fixture = TestBed.createComponent(Host);
  if (selection) fixture.componentInstance.selection.set(selection);
  configure?.(fixture.componentInstance);
  fixture.detectChanges();
  const root = fixture.nativeElement as HTMLElement;
  const modes = () => Array.from(root.querySelectorAll<HTMLButtonElement>('gr-select-button button'));
  const pick = (label: string) => {
    modes().find((button) => button.textContent?.trim() === label)!.click();
    fixture.detectChanges();
  };
  return { fixture, root, host: fixture.componentInstance, modes, pick };
}

function addTarget(fixture: ReturnType<typeof render>['fixture'], root: HTMLElement, text: string): string[] {
  const field = root.querySelector<HTMLInputElement>('gr-autocomplete input')!;
  field.value = text;
  field.dispatchEvent(new Event('input'));
  fixture.detectChanges();
  return Array.from(document.querySelectorAll<HTMLElement>('.gr-autocomplete__option')).map((option) => option.textContent?.trim() ?? '');
}

describe('ApiKeyTargetPermissionsComponent', () => {
  it('offers All, None and Specific and hides All when not allowed', () => {
    expect(render().modes().map((button) => button.textContent?.trim())).toEqual(['All', 'None', 'Specific']);
    TestBed.resetTestingModule();
    expect(render(undefined, (host) => host.allowAll.set(false)).modes().map((button) => button.textContent?.trim())).toEqual(['None', 'Specific']);
  });

  it('emits the permissions on all targets after picking All', () => {
    const { host, pick, root } = render();
    pick('All');
    expect(host.selection()).toEqual({ mode: 'all', all: ['viewProject'], targets: [] });
    expect(root.querySelectorAll('app-permission-picker')).toHaveLength(1);
  });

  it('adds a searched target with the default permissions and removes it again', async () => {
    const { fixture, host, pick, root } = render();
    pick('Specific');
    expect(host.selection()).toEqual({ mode: 'specific', all: [], targets: [] });
    expect(addTarget(fixture, root, 'shop')).toEqual(['Web Shopweb']);
    document.querySelector<HTMLElement>('.gr-autocomplete__option')!.click();
    fixture.detectChanges();
    expect(host.selection()).toEqual({ mode: 'specific', all: [], targets: [{ name: 'web', permissions: ['viewProject'] }] });
    expect(root.querySelector('.target-name')?.textContent).toContain('Web Shop');
    expect(addTarget(fixture, root, '')).toEqual(['api']);

    root.querySelector<HTMLButtonElement>('button[aria-label="Remove Web Shop"]')!.click();
    fixture.detectChanges();
    expect(host.selection().targets).toEqual([]);
  });

  it('ticks on an added target only the defaults the owner may grant', () => {
    const { fixture, host, pick, root } = render();
    pick('Specific');
    addTarget(fixture, root, 'api');
    document.querySelector<HTMLElement>('.gr-autocomplete__option')!.click();
    fixture.detectChanges();
    expect(host.selection().targets).toEqual([{ name: 'api', permissions: [] }]);
  });

  it('changes the permissions of one target row', async () => {
    const { fixture, host, root } = render(toPermissionsSelection([], [{ name: 'web', permissions: ['viewProject'] }]));
    root.querySelectorAll<HTMLInputElement>('.target-row input[type=checkbox]')[1].click();
    fixture.detectChanges();
    await fixture.whenStable();
    expect(host.selection().targets).toEqual([{ name: 'web', permissions: ['viewProject', 'editTask'] }]);
  });

  it('shows permissions on all targets next to specific rows and lets the user drop them', () => {
    const { fixture, host, root } = render(toPermissionsSelection(['viewProject'], [{ name: 'web', permissions: ['editTask'] }]));
    expect(host.selection().mode).toBe('specific');
    expect(root.textContent).toContain('All Projects');
    root.querySelector<HTMLButtonElement>('button[aria-label="Remove All Projects"]')!.click();
    fixture.detectChanges();
    expect(host.selection()).toEqual({ mode: 'specific', all: [], targets: [{ name: 'web', permissions: ['editTask'] }] });
  });

  it('keeps locked targets without a mode switch or remove button', () => {
    const { root, modes } = render(toPermissionsSelection([], [], ['web']), (host) => host.locked.set(['web']));
    expect(modes()).toHaveLength(0);
    expect(root.querySelector('.target-name')?.textContent).toContain('Web Shop');
    expect(root.querySelector('button[aria-label="Remove Web Shop"]')).toBeNull();
  });

  it('clears specific targets when switching to None', () => {
    const { host, pick } = render(toPermissionsSelection([], [{ name: 'web', permissions: ['viewProject'] }]));
    pick('None');
    expect(host.selection()).toEqual({ mode: 'none', all: [], targets: [] });
  });
});

describe('toPermissionsSelection', () => {
  it('picks the mode from the stored lists and puts locked targets first', () => {
    expect(toPermissionsSelection([], [])).toEqual({ mode: 'none', all: [], targets: [] });
    expect(toPermissionsSelection(['viewProject'], [])).toEqual({ mode: 'all', all: ['viewProject'], targets: [] });
    expect(toPermissionsSelection([], [{ name: 'a', permissions: ['x'] }, { name: 'b', permissions: ['y'] }], ['b'])).toEqual({
      mode: 'specific',
      all: [],
      targets: [{ name: 'b', permissions: ['y'] }, { name: 'a', permissions: ['x'] }],
    });
  });
});
