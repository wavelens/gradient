/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { WorkerCardWorkerInput } from '../worker-card/worker-card.component';
import { ProxyWorkersComponent } from './proxy-workers.component';

const live = {
  capabilities: {}, architectures: ['x86_64-linux'], system_features: [], max_concurrent_builds: 4, assigned_job_count: 1, draining: false,
} as unknown as NonNullable<WorkerCardWorkerInput['live']>;

function added(worker_id: string, overrides: Partial<WorkerCardWorkerInput> = {}): WorkerCardWorkerInput {
  return {
    worker_id, display_name: `VM ${worker_id}`, registered_at: '2026-01-01T00:00:00', active: true, gradient_ci: false, connected: true,
    enable_network: true, enable_secrets: false, enable_exec: false, enable_eval: true, enable_build: true, can_manage_workers: false,
    max_added_workers: 50, requested_by_admin: false, live, via: { worker_id: 'p1', display_name: 'Proxy' }, ...overrides,
  };
}

function render(workers: WorkerCardWorkerInput[], canDrain = true) {
  const fixture = TestBed.createComponent(ProxyWorkersComponent<WorkerCardWorkerInput>);
  fixture.componentRef.setInput('proxyName', 'Proxy');
  fixture.componentRef.setInput('workers', workers);
  fixture.componentRef.setInput('canDrain', canDrain);
  const events: string[] = [];
  fixture.componentInstance.drain.subscribe((worker) => events.push(`drain ${worker.worker_id}`));
  fixture.componentInstance.undrain.subscribe((worker) => events.push(`undrain ${worker.worker_id}`));
  fixture.detectChanges();
  const root = fixture.nativeElement as HTMLElement;
  return {
    fixture,
    events,
    root,
    items: () => Array.from(root.querySelectorAll<HTMLElement>('[role="list"] > [role="listitem"]')),
    drainButtons: () => Array.from(root.querySelectorAll<HTMLButtonElement>('app-worker-drain-button button')),
  };
}

describe('ProxyWorkersComponent', () => {
  it('lists the workers in a named list, each with the proxy it came from', () => {
    const { root, items } = render([added('a1'), added('a2')]);
    expect(root.querySelector('[role="list"]')?.getAttribute('aria-label')).toBe('Workers of Proxy');
    expect(items()).toHaveLength(2);
    expect(items()[0].textContent).toContain('VM a1');
    expect(items()[0].querySelector('.worker-source')?.textContent).toContain('via Proxy');
  });

  it('removes the list while it is closed', () => {
    const { fixture, root, items } = render([added('a1')]);
    root.querySelector<HTMLButtonElement>('[aria-expanded]')!.click();
    fixture.detectChanges();
    expect(items()).toHaveLength(0);
  });

  it('drains or undrains the one worker of the row, with the worker named for screen readers', () => {
    const { drainButtons, events } = render([added('a1'), added('a2', { requested_by_admin: true, live: { ...live, draining: true } })]);
    expect(drainButtons().map((b) => b.getAttribute('aria-label'))).toEqual(['Drain VM a1', 'Undrain VM a2']);
    drainButtons().forEach((b) => b.click());
    expect(events).toEqual(['drain a1', 'undrain a2']);
  });

  it('offers nothing on a worker that is offline or drains through its proxy, or without the permission', () => {
    const drainedByProxy = added('a1', { live: { ...live, draining: true } });
    expect(render([drainedByProxy, added('a2', { connected: false, live: null })]).drainButtons()).toHaveLength(0);
    expect(render([added('a1')], false).drainButtons()).toHaveLength(0);
  });

  it('shows no list for a proxy without workers', () => {
    const { root } = render([]);
    expect(root.textContent).toContain('0 workers');
    expect(root.querySelector('[role="list"]')).toBeNull();
  });
});
