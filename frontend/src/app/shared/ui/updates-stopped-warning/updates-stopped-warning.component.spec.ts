/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { vi } from 'vitest';
import { UpdatesStoppedWarningComponent } from './updates-stopped-warning.component';

describe('UpdatesStoppedWarningComponent', () => {
  it('show the reason and emit retry on a click', () => {
    const fixture = TestBed.createComponent(UpdatesStoppedWarningComponent);
    const retry = vi.fn();
    fixture.componentRef.setInput('reason', 'No access to this run.');
    fixture.componentInstance.retry.subscribe(retry);
    fixture.detectChanges();
    const root = fixture.nativeElement as HTMLElement;

    expect(root.textContent).toContain('Updates stopped. No access to this run.');
    root.querySelector('button')?.click();
    expect(retry).toHaveBeenCalledOnce();
  });
});
