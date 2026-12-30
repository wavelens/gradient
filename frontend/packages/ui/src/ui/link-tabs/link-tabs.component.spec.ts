/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { Router, provideRouter } from '@angular/router';
import { LinkTabsComponent, type LinkTab } from './link-tabs.component';

@Component({ standalone: true, template: '' })
class PageComponent {}

async function renderTabsOnInvitesPage(tabs: LinkTab[]) {
  const scrolled: { element: HTMLElement; options: unknown }[] = [];
  const { scrollTo, scrollIntoView } = HTMLElement.prototype;
  const record = function (this: HTMLElement, options?: unknown) {
    scrolled.push({ element: this, options });
  };
  Object.assign(HTMLElement.prototype, { scrollTo: record, scrollIntoView: record });
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
    return this.classList.contains('is-active') ? new DOMRect(300, 900, 100, 40) : new DOMRect(20, 900, 200, 40);
  });
  onTestFinished(() => {
    Object.assign(HTMLElement.prototype, { scrollTo, scrollIntoView });
    vi.restoreAllMocks();
  });
  TestBed.configureTestingModule({
    providers: [provideRouter([{ path: '**', component: PageComponent }])],
  });
  await TestBed.inject(Router).navigateByUrl('/settings/invites');
  const fixture = TestBed.createComponent(LinkTabsComponent);
  fixture.componentRef.setInput('ariaLabel', 'Settings');
  fixture.componentRef.setInput('tabs', tabs);
  const settle = async () => {
    fixture.detectChanges();
    await fixture.whenStable();
    fixture.detectChanges();
  };
  await settle();
  return { fixture, scrolled, settle };
}

describe('gr-link-tabs', () => {
  it('scrolls the active tab to the middle of the row, clear of the edge fade and never the page', async () => {
    const { fixture, scrolled } = await renderTabsOnInvitesPage([
      { label: 'Profile', link: ['/settings', 'profile'] },
      { label: 'Invites', link: ['/settings', 'invites'] },
    ]);

    const active = (fixture.nativeElement as HTMLElement).querySelector('.is-active');
    expect(active?.textContent).toBe('Invites');
    expect(scrolled.at(-1)).toEqual({ element: active?.closest('nav'), options: { left: 230 } });
    expect(new Set(scrolled.map(({ element }) => element)).size).toBe(1);
  });

  it('scrolls the active tab back into view after its label changes', async () => {
    const { fixture, scrolled, settle } = await renderTabsOnInvitesPage([
      { label: 'Profile', link: ['/settings', 'profile'] },
      { label: 'Invites', link: ['/settings', 'invites'] },
    ]);
    scrolled.length = 0;

    fixture.componentRef.setInput('tabs', [
      { label: 'Profile', link: ['/settings', 'profile'] },
      { label: 'Invites (6)', link: ['/settings', 'invites'] },
    ]);
    await settle();

    const active = (fixture.nativeElement as HTMLElement).querySelector<HTMLElement>('.is-active');
    expect(active?.textContent).toBe('Invites (6)');
    expect(scrolled.at(-1)).toEqual({ element: active?.closest('nav'), options: { left: 230 } });
  });

  it.each([
    { resized: 'active tab link', target: (root: HTMLElement) => root.querySelector('.is-active') },
    { resized: 'tab row after a window resize', target: (root: HTMLElement) => root.querySelector('nav') },
  ])('scrolls the active tab link back to the middle when the $resized changes size', async ({ target }) => {
    const observed: { target: Element; notify: () => void }[] = [];
    vi.stubGlobal('ResizeObserver', class {
      constructor(private readonly callback: () => void) {}
      observe(target: Element) {
        observed.push({ target, notify: this.callback });
      }
      disconnect() {}
    });
    onTestFinished(() => {
      vi.unstubAllGlobals();
    });
    const { fixture, scrolled } = await renderTabsOnInvitesPage([
      { label: 'Profile', link: ['/settings', 'profile'] },
      { label: 'Invites', link: ['/settings', 'invites'] },
    ]);
    const root = fixture.nativeElement as HTMLElement;
    const resized = target(root);
    expect(resized).not.toBeNull();
    const watch = observed.filter((entry) => entry.target === resized).at(-1);
    expect(watch).toBeDefined();
    scrolled.length = 0;

    watch?.notify();

    expect(scrolled).toEqual([{ element: root.querySelector('nav'), options: { left: 230 } }]);
  });
});
