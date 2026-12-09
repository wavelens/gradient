/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { AccessState } from '@core/models/access.model';
import { ItemSettingsButtonComponent } from './item-settings-button.component';

describe('ItemSettingsButtonComponent', () => {
  function render(access: AccessState | null) {
    const fixture = TestBed.createComponent(ItemSettingsButtonComponent);
    fixture.componentRef.setInput('access', access);
    fixture.componentRef.setInput('itemName', 'cache main');
    fixture.detectChanges();
    const button = (fixture.nativeElement as HTMLElement).querySelector('button');
    return { fixture, button };
  }

  it.each([
    [{ managed: true, canEdit: true, canTrigger: true }, 'View cache main'],
    [{ managed: true, canEdit: false, canTrigger: false }, 'View cache main'],
    [{ managed: false, canEdit: true, canTrigger: true }, 'Edit cache main'],
  ])('labels the button for %o as %s', (access, label) => {
    expect(render(access).button?.getAttribute('aria-label')).toBe(label);
  });

  it.each([null, { managed: false, canEdit: false, canTrigger: false }])('shows no button for %o', (access) => {
    expect(render(access).button).toBeNull();
  });

  it('reports clicks', () => {
    const { fixture, button } = render({ managed: true, canEdit: false, canTrigger: false });
    let clicks = 0;
    fixture.componentInstance.editOrViewClick.subscribe(() => clicks++);
    button!.click();
    expect(clicks).toBe(1);
  });
});
