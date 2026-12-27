/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { WorkerAddPermissionFieldsComponent } from './worker-add-permission-fields.component';

describe('WorkerAddPermissionFieldsComponent', () => {
  it('replaces an invalid maximum with the default once adding workers is turned off', async () => {
    const fixture = TestBed.createComponent(WorkerAddPermissionFieldsComponent);
    fixture.componentRef.setInput('value', { can_manage_workers: true, max_added_workers: 1001 });
    fixture.componentRef.setInput('idPrefix', 'worker');
    fixture.detectChanges();
    await fixture.whenStable();
    fixture.detectChanges();
    const root = fixture.nativeElement as HTMLElement;

    root.querySelector<HTMLInputElement>('#worker-can-manage-workers')!.click();

    expect(fixture.componentInstance.value()).toEqual({ can_manage_workers: false, max_added_workers: 50 });
  });
});
