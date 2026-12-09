/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { Router, provideRouter } from '@angular/router';
import { RouterTestingHarness } from '@angular/router/testing';
import { NEVER, Observable, map, of, tap, throwError, timer } from 'rxjs';
import type { Mock } from 'vitest';
import { DashboardComponent } from './dashboard.component';
import { signal } from '@angular/core';
import { AuthService } from '@core/services/auth.service';
import { ConfigService } from '@core/services/config.service';
import { ProjectsService } from '@core/services/projects.service';
import { TasksService } from '@core/services/tasks.service';
import { DashboardService } from '@core/services/dashboard.service';
import { StarsService } from '@core/services/stars.service';
import { PendingUserDecisionsService } from '@core/services/pending-invites.service';
import { YearlyRecapAutoOpenService } from '@core/yearly-instance-summary/yearly-recap-auto-open.service';
import type { YearlyRecapResponse } from '@core/models';

type RailStub = { projects: unknown[]; caches: unknown[] };

let service: Record<'rail' | 'stats' | 'tasks' | 'activity', Mock>;

function configure(rail: RailStub | Observable<RailStub>, pendingRequests = 0, recap: YearlyRecapResponse | null = null, canCreateProject = true) {
  service = {
    rail: vi.fn(() => (rail instanceof Observable ? rail : of(rail))),
    stats: vi.fn(() => of({ cpu_time_ms: 0, cpu_time_ms_7d: 0, builds_completed: 0, cache_size_bytes: 0, workers: { used_build_slot_count: 0, total_build_slots: 0 }, queue_wait_p50_ms: 0 })),
    tasks: vi.fn(() => of({ counts: { all: 0, failing: 0, starred: 0 }, total: 0, tasks: [] })),
    activity: vi.fn(() => of({ days: [] })),
  };
  TestBed.configureTestingModule({
    imports: [DashboardComponent],
    providers: [
      provideRouter([{ path: '', component: DashboardComponent }]),
      { provide: PendingUserDecisionsService, useValue: { count: () => pendingRequests } },
      { provide: StarsService, useValue: { set: () => of(true), changed$: NEVER } },
      { provide: DashboardService, useValue: service },
      { provide: AuthService, useValue: { user: signal(null), isAuthenticated: () => true } },
      { provide: ConfigService, useValue: { createProject: 'everyone', canCreate: () => canCreateProject } },
      { provide: ProjectsService, useValue: {} },
      { provide: TasksService, useValue: {} },
      { provide: YearlyRecapAutoOpenService, useValue: { recap: signal(recap), reopenRecapSlideShowFromDashboardCard: () => undefined } },
    ],
  });
}

function render(rail: RailStub | Observable<RailStub>, pendingRequests = 0, recap: YearlyRecapResponse | null = null, canCreateProject = true) {
  configure(rail, pendingRequests, recap, canCreateProject);
  const f = TestBed.createComponent(DashboardComponent);
  f.detectChanges();
  f.detectChanges();
  return f.nativeElement as HTMLElement;
}

async function renderAtUrl(url: string) {
  configure({ projects: [], caches: [] });
  const harness = await RouterTestingHarness.create();
  const router = TestBed.inject(Router);
  const navigate = vi.spyOn(router, 'navigate');
  await harness.navigateByUrl(url, DashboardComponent);
  harness.detectChanges();
  await harness.fixture.whenStable();
  return { root: harness.routeNativeElement as HTMLElement, router, navigate };
}

describe('DashboardComponent', () => {
  it('leads a new user with the repository URL input only', () => {
    const root = render({ projects: [], caches: [] });
    expect(root.querySelector('[data-testid="dashboard-start"] app-add-repository')).not.toBeNull();
    expect(root.querySelector('app-dashboard-task-table')).toBeNull();
    expect(root.querySelector('app-dashboard-stats')).toBeNull();
    expect(root.querySelector('app-dashboard-rail')?.classList).toContain('hidden');
  });

  it('tells a new user without permission to create projects whom to ask instead of offering the URL input', () => {
    const root = render({ projects: [], caches: [] }, 0, null, false);
    const start = root.querySelector('[data-testid="dashboard-start"]');
    expect(start?.querySelector('app-add-repository')).toBeNull();
    expect(start?.textContent).toContain('Ask a project administrator to add this account to a project.');
  });

  it('shows the router blocks once the user has something', () => {
    const root = render({ projects: [{ name: 'p', display_name: 'P', starred: false, tier: 'member', status: null, task_count: 1 }], caches: [] });
    for (const sel of ['app-dashboard-stats', 'app-dashboard-task-table', 'app-dashboard-activity', 'app-dashboard-rail']) {
      expect(root.querySelector(sel)).not.toBeNull();
    }
    expect(root.querySelector('[data-testid="dashboard-start"]')).toBeNull();
  });

  it('puts the repository URL above the stats for a returning user who may create projects', () => {
    const project = { name: 'p', display_name: 'P', starred: false, tier: 'member', status: null, task_count: 1 };
    const root = render({ projects: [project], caches: [] });
    const layout = root.querySelector('.layout')!;
    expect(layout.firstElementChild?.getAttribute('data-testid')).toBe('dashboard-repository-url');
    expect(layout.querySelector('#add-repository-url')).not.toBeNull();
  });

  it('leaves the repository URL off the dashboard of a returning user who may not create projects', () => {
    const project = { name: 'p', display_name: 'P', starred: false, tier: 'member', status: null, task_count: 1 };
    const root = render({ projects: [project], caches: [] }, 0, null, false);
    expect(root.querySelector('app-add-repository')).toBeNull();
    expect(root.querySelector('app-dashboard-task-table')).not.toBeNull();
  });

  it('leads with the repository URL input while the user has caches but no project', () => {
    const root = render({ projects: [], caches: [{ name: 'c', display_name: 'C', starred: false, nar_count: 0 }] });
    expect(root.querySelector('app-dashboard-stats')).toBeNull();
    expect(root.querySelector('app-dashboard-task-table')).toBeNull();
    expect(root.querySelector('[data-testid="dashboard-start"] app-add-repository')).not.toBeNull();
  });

  it('loads the router blocks alongside the rail instead of waiting for it', () => {
    const root = render(NEVER);
    expect(root.querySelector('app-dashboard-stats')).not.toBeNull();
    expect(root.querySelector('app-dashboard-task-table')).not.toBeNull();
    expect(root.querySelector('[data-testid="dashboard-start"]')).toBeNull();
    expect(root.querySelector('gr-loading-spinner')).toBeNull();
  });

  it('counts every request waiting for the user and links to the Requests page', () => {
    const root = render({ projects: [], caches: [] }, 2);
    const banner = root.querySelector('[data-testid="pending-invitations-and-access-requests-banner"]');
    expect(banner?.textContent?.replace(/\s+/g, ' ')).toContain('2 requests need a decision');
    expect(banner?.querySelector('a')?.getAttribute('href')).toBe('/settings/invites');
  });

  it('uses the singular for one waiting request', () => {
    const root = render({ projects: [], caches: [] }, 1);
    expect(root.querySelector('[data-testid="pending-invitations-and-access-requests-banner"]')?.textContent?.replace(/\s+/g, ' ')).toContain('1 request needs a decision');
  });

  it('reloads stats, tasks, activity and rail while the tab stays open', () => {
    vi.useFakeTimers();
    try {
      render({ projects: [{ name: 'p', display_name: 'P', starred: false, tier: 'member', status: null, task_count: 1 }], caches: [] });
      vi.advanceTimersByTime(15_000);
      expect(service.stats).toHaveBeenCalledTimes(2);
      expect(service.tasks).toHaveBeenCalledTimes(2);
      expect(service.rail).toHaveBeenCalledTimes(2);
      expect(service.activity).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('still refreshes the task rows when a faster section fails or another one hangs', () => {
    vi.useFakeTimers();
    try {
      render({ projects: [{ name: 'p', display_name: 'P', starred: false, tier: 'member', status: null, task_count: 1 }], caches: [] });
      let deliveredTaskPages = 0;
      service.tasks.mockImplementation(() =>
        timer(500).pipe(map(() => ({ counts: { all: 0, failing: 0, starred: 0 }, total: 0, tasks: [] })), tap(() => deliveredTaskPages++)),
      );
      service.activity.mockImplementation(() => throwError(() => ({ status: 503 })));
      service.stats.mockImplementation(() => NEVER);
      vi.advanceTimersByTime(15_500);
      expect(deliveredTaskPages).toBe(1);
      vi.advanceTimersByTime(15_000);
      expect(deliveredTaskPages).toBe(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('names the failed sections in one page banner and loads only those again on retry', () => {
    const root = render(throwError(() => ({ status: 503 })));
    expect(root.querySelectorAll('gr-message-banner').length).toBe(1);
    expect(root.querySelector('gr-message-banner')?.textContent).toContain("Couldn't load projects and caches.");
    (root.querySelector('gr-message-banner button') as HTMLElement).click();
    expect(service.rail).toHaveBeenCalledTimes(2);
    expect(service.stats).toHaveBeenCalledTimes(1);
  });

  it('shows the expired Git host connection attempt once and removes the parameter from the URL', async () => {
    const { root, router, navigate } = await renderAtUrl('/?oauth_error=expired');
    expect(root.querySelector('[data-testid="oauth-error-banner"]')?.textContent).toContain(
      'The approval took over 10 minutes, or a different browser session approved the connection. Open the project and start the connection again.',
    );
    expect(router.url).toBe('/');
    expect(navigate.mock.calls[0]?.[1]?.replaceUrl).toBe(true);
  });

  it('shows no message for an unknown oauth_error value and removes it from the URL', async () => {
    const { root, router } = await renderAtUrl('/?oauth_error=<b>link</b>');
    expect(root.querySelector('[data-testid="oauth-error-banner"]')).toBeNull();
    expect(router.url).toBe('/');
  });

  it('shows no message and changes no URL without an oauth_error parameter', async () => {
    const { root, navigate } = await renderAtUrl('/');
    expect(root.querySelector('[data-testid="oauth-error-banner"]')).toBeNull();
    expect(navigate).not.toHaveBeenCalled();
  });

  it('shows no requests banner without pending requests', () => {
    expect(render({ projects: [], caches: [] }).querySelector('[data-testid="pending-invitations-and-access-requests-banner"]')).toBeNull();
  });

  it('Display the Gradient Wrapped card while a recap is present', () => {
    const rail = { projects: [{ name: 'p', display_name: 'P', starred: false, tier: 'member' as const, status: null, task_count: 1 }], caches: [] };
    expect(render(rail).querySelector('app-dashboard-yearly-recap-card section')).toBeNull();
    TestBed.resetTestingModule();
    const recap = { year: 2026, created_at: '2026-12-01T00:00:00', data_since: '2026-01-01', opened: true, statistics: {} };
    const root = render(rail, 0, recap);
    expect(root.querySelector('app-dashboard-yearly-recap-card')?.textContent).toContain('Your Gradient Wrapped 2026');
  });

  it('keeps the Gradient Wrapped card away from the first steps of a new user', () => {
    const recap = { year: 2026, created_at: '2026-12-01T00:00:00', data_since: '2026-01-01', opened: true, statistics: {} };
    expect(render({ projects: [], caches: [] }, 0, recap).querySelector('app-dashboard-yearly-recap-card')).toBeNull();
  });
});
