/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { mediaQuerySignal } from './media-query-signal';

@Component({ standalone: true, template: `{{ isPhone() ? 'phone' : 'desktop' }}` })
class HostComponent {
  isPhone = mediaQuerySignal('(max-width: 576px)');
}

describe('mediaQuerySignal', () => {
  afterEach(() => void vi.unstubAllGlobals());

  it('follows the width of the window until its component is destroyed', () => {
    const list = Object.assign(new EventTarget(), { matches: true });
    vi.stubGlobal('matchMedia', () => list);
    const fixture = TestBed.createComponent(HostComponent);
    fixture.detectChanges();
    const root = fixture.nativeElement as HTMLElement;
    expect(root.textContent).toBe('phone');
    const change = (matches: boolean) => list.dispatchEvent(Object.assign(new Event('change'), { matches }));
    change(false);
    fixture.detectChanges();
    expect(root.textContent).toBe('desktop');
    fixture.destroy();
    change(true);
    expect(fixture.componentInstance.isPhone()).toBe(false);
  });

  it('is false in a browser without media queries', () => {
    vi.stubGlobal('matchMedia', undefined);
    expect(TestBed.runInInjectionContext(() => mediaQuerySignal('(max-width: 576px)'))()).toBe(false);
  });
});
