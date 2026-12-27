/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { WorkerListEntry } from '@core/models';
import { ProxyWorkersToggleComponent } from './proxy-workers-toggle.component';

const live = { draining: false, assigned_job_count: 0, max_concurrent_builds: 1 };

function workers(count: number, overrides: Partial<WorkerListEntry> = {}): WorkerListEntry[] {
  return Array.from({ length: count }, (_, i) => ({ worker_id: `w${i}`, connected: true, live, ...overrides }));
}

function render(list: WorkerListEntry[], showWithoutWorkers = false): ComponentFixture<ProxyWorkersToggleComponent> {
  const fixture = TestBed.createComponent(ProxyWorkersToggleComponent);
  fixture.componentRef.setInput('workers', list);
  fixture.componentRef.setInput('showWithoutWorkers', showWithoutWorkers);
  fixture.detectChanges();
  return fixture;
}

const toggleButton = (fixture: ComponentFixture<unknown>) => (fixture.nativeElement as HTMLElement).querySelector('button');

describe('ProxyWorkersToggleComponent', () => {
  it('counts the workers and names only the states that need attention', () => {
    const list = [
      ...workers(2),
      ...workers(1, { connected: false, live: null }),
      ...workers(1, { live: { ...live, disk_almost_full: true } }),
      ...workers(1, { live: { ...live, draining: true } }),
    ];
    const root = render(list).nativeElement as HTMLElement;
    expect(root.querySelector('button')?.textContent).toContain('proxy \u00b7 5 workers');
    expect(Array.from(root.querySelectorAll('gr-badge')).map((b) => b.textContent?.trim())).toEqual(['1 offline', '1 disk full', '1 draining']);

    expect(render(workers(1)).nativeElement.textContent).toContain('proxy \u00b7 1 worker');
    expect(render(workers(1)).nativeElement.querySelector('gr-badge')).toBeNull();
  });

  it('starts open with few workers and closed with many, then keeps what the user picked', () => {
    expect(toggleButton(render(workers(5)))?.getAttribute('aria-expanded')).toBe('true');

    const many = render(workers(50));
    expect(toggleButton(many)?.getAttribute('aria-expanded')).toBe('false');
    toggleButton(many)!.click();
    many.componentRef.setInput('workers', workers(51));
    many.detectChanges();
    expect(toggleButton(many)?.getAttribute('aria-expanded')).toBe('true');
  });

  it('closes a list that filled up by polling when the user never picked', () => {
    const fixture = render([]);
    fixture.componentRef.setInput('workers', workers(50));
    fixture.detectChanges();
    expect(toggleButton(fixture)?.getAttribute('aria-expanded')).toBe('false');
  });

  it('names the proxy on the button, so several proxies can be told apart', () => {
    const list = workers(2, { via: { worker_id: 'p', display_name: 'Builder' } });
    expect(toggleButton(render(list))?.getAttribute('aria-label')).toBe('proxy \u00b7 2 workers of Builder');
  });

  it('says 0 workers without a button, but only where the worker is known to be a proxy', () => {
    const proxy = render([], true);
    expect(proxy.nativeElement.textContent.trim()).toBe('proxy \u00b7 0 workers');
    expect(toggleButton(proxy)).toBeNull();
    expect(render([]).nativeElement.textContent.trim()).toBe('');
  });
});
