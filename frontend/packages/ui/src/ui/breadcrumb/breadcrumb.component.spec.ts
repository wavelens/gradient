/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { BreadcrumbComponent, type Crumb } from './breadcrumb.component';

function renderBreadcrumbWithCrumbs(trail: Crumb[]): HTMLElement {
  TestBed.configureTestingModule({ providers: [provideRouter([])] });
  const fixture = TestBed.createComponent(BreadcrumbComponent);
  fixture.componentRef.setInput('trail', trail);
  fixture.detectChanges();
  return fixture.nativeElement as HTMLElement;
}

describe('gr-breadcrumb', () => {
  it('link every crumb except the last one, and render the last crumb as the current page', () => {
    const root = renderBreadcrumbWithCrumbs([
      { label: 'acme', link: ['/project', 'acme'] },
      { label: 'Tasks', link: ['/project', 'acme', 'tasks'] },
      { label: 'web', link: ['/project', 'acme', 'tasks', 'web'] },
    ]);

    const links = Array.from(root.querySelectorAll('a.breadcrumb-link')).map((link) => link.getAttribute('href'));
    expect(links).toEqual(['/project/acme', '/project/acme/tasks']);
    const current = root.querySelector('.breadcrumb-current');
    expect(current?.textContent?.trim()).toBe('web');
    expect(current?.getAttribute('aria-current')).toBe('page');
    expect(root.querySelectorAll('.breadcrumb-separator')).toHaveLength(2);
  });

  it('marks long names, which are the only ones cut off', () => {
    const root = renderBreadcrumbWithCrumbs([
      { label: 'Projects', link: ['/projects'] },
      { label: 'building-automation', link: ['/project', 'building-automation'] },
      { label: 'Releases' },
    ]);

    expect(Array.from(root.querySelectorAll('.breadcrumb-name')).map((crumb) => crumb.textContent?.trim())).toEqual(['building-automation']);
  });

  it('sets a shortened name to the width of its visible text and gives it the full width again when there is room', () => {
    let isNarrow = true;
    let resize = () => {};
    vi.stubGlobal('ResizeObserver', class { constructor(callback: () => void) { resize = callback; } observe() {} disconnect() {} });
    Object.defineProperty(document, 'fonts', { configurable: true, value: { ready: Promise.resolve() } });
    onTestFinished(() => {
      vi.unstubAllGlobals();
      vi.restoreAllMocks();
      Reflect.deleteProperty(document, 'fonts');
    });
    vi.spyOn(HTMLElement.prototype, 'scrollWidth', 'get').mockImplementation(() => (isNarrow ? 190 : 0));
    vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, 0, 77, 20));
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({ measureText: (text: string) => ({ width: text.length * 10 }) } as never);
    const name = renderBreadcrumbWithCrumbs([{ label: 'building-automation' }]).querySelector<HTMLElement>('.breadcrumb-name')!;
    expect(name.style.width).toBe('71px');
    isNarrow = false;
    resize();
    expect(name.style.width).toBe('');
  });

  it('show a placeholder during loading of the crumb name', () => {
    const root = renderBreadcrumbWithCrumbs([{ label: null, link: ['/project', 'acme'] }, { label: 'Tasks' }]);

    expect(root.querySelector('a.breadcrumb-link gr-skeleton')).not.toBeNull();
    expect(root.querySelector('.breadcrumb-current gr-skeleton')).toBeNull();
  });
});
