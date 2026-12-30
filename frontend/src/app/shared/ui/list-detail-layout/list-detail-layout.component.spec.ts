/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { ListDetailLayoutComponent } from './list-detail-layout.component';

@Component({
  imports: [ListDetailLayoutComponent],
  template: `
    <gr-list-detail-layout [showOpenedEntry]="opened()">
      <ul slot="list"><li>curl</li></ul>
      <p>License</p>
    </gr-list-detail-layout>
  `,
})
class HostComponent {
  opened = signal(true);
}

function render() {
  const fixture = TestBed.createComponent(HostComponent);
  fixture.detectChanges();
  return { fixture, layout: (fixture.nativeElement as HTMLElement).querySelector('gr-list-detail-layout')! };
}

describe('ListDetailLayoutComponent', () => {
  function measure(layout: HTMLElement, { top = 300, detail }: { top?: number; detail: number }) {
    vi.stubGlobal('innerHeight', 900);
    onTestFinished(() => void vi.unstubAllGlobals());
    vi.spyOn(layout, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, top, 1200, detail));
    vi.spyOn(layout.querySelector<HTMLElement>('.opened-entry')!, 'offsetHeight', 'get').mockReturnValue(detail);
    window.dispatchEvent(new Event('resize'));
    return layout.style.getPropertyValue('--list-panel-max-height');
  }

  it('lets the list beside a short detail reach the end of the window', () => {
    const layout = render().layout as HTMLElement;
    expect(measure(layout, { detail: 400 })).toBe('576px');
  });

  it('gives the list beside a long detail the height of the window, whatever part of the page is in view', () => {
    const layout = render().layout as HTMLElement;
    expect(measure(layout, { detail: 2000 })).toBe('852px');
    vi.stubGlobal('scrollY', 800);
    expect(measure(layout, { top: -500, detail: 2000 })).toBe('852px');
  });

  it('waits for the next frame after the page changed its height', () => {
    let pageResized = () => {};
    let nextFrame = () => {};
    vi.stubGlobal('ResizeObserver', class { constructor(callback: () => void) { pageResized = callback; } observe() {} disconnect() {} });
    vi.stubGlobal('requestAnimationFrame', (callback: () => void) => ((nextFrame = callback), 1));
    vi.stubGlobal('innerHeight', 900);
    onTestFinished(() => void vi.unstubAllGlobals());
    const { layout } = render();
    const height = () => (layout as HTMLElement).style.getPropertyValue('--list-panel-max-height');
    const before = height();
    vi.spyOn(layout, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, 200, 360, 500));
    pageResized();
    expect(height()).toBe(before);
    nextFrame();
    expect(height()).toBe('676px');
  });

  it('marks the opened entry, because phones show either the list or the entry', () => {
    const { fixture, layout } = render();
    expect(layout.classList).toContain('shows-opened-entry');
    fixture.componentInstance.opened.set(false);
    fixture.detectChanges();
    expect(layout.classList).not.toContain('shows-opened-entry');
  });
});
