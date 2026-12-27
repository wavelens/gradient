/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { EMPTY, Subject, of, throwError } from 'rxjs';
import { ConfirmDialogComponent, ConfirmRequest, ConfirmService } from '@shared/confirm';
import { ActivatedRoute } from '@angular/router';
import { WorkersComponent } from './workers.component';
import { WorkersService } from '@core/services/workers.service';
import { ProjectsService } from '@core/services/projects.service';
import { projectRouteStub } from '@core/resolvers/access-route.testing';
import { ConfigService } from '@core/services/config.service';
import { AccessState } from '@core/models/access.model';
import type { CacheSubscriptionItem, Permission, TeamGrantEntry } from '@core/models';
import { TeamsService } from '@core/services/teams.service';
import { AuthService } from '@core/services/auth.service';
import { signal } from '@angular/core';
import { MenuItem } from '@gradient/ui/ui';
import { ProjectWorkerEntry } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';

const notify = { success: vi.fn(), failure: vi.fn() };
const confirm = vi.fn();

type MockedProjects = {
  getProject: ReturnType<typeof vi.fn>;
  getSubscribedCaches: ReturnType<typeof vi.fn>;
};


const workerUnmanaged: ProjectWorkerEntry = {
  worker_id: 'w1',
  display_name: 'Builder',
  registered_at: '2026-01-01T00:00:00',
  active: true,
  gradient_ci: false,
  connected: false,
  enable_network: true,
  enable_secrets: true,
  enable_exec: false,
  enable_eval: true,
  enable_build: true,
  can_manage_workers: false,
  max_added_workers: 50,
  requested_by_admin: false,
};

const workerOfTeam: ProjectWorkerEntry = {
  worker_id: 'w3',
  display_name: 'Team worker',
  registered_at: '2026-01-01T00:00:00',
  active: true,
  team: 'platform',
  team_display_name: 'Platform Team',
  gradient_ci: false,
  connected: false,
  enable_network: true,
  enable_secrets: true,
  enable_exec: false,
  enable_eval: true,
  enable_build: true,
  can_manage_workers: false,
  max_added_workers: 50,
  requested_by_admin: false,
};

function setup(opts: {
  access: AccessState;
  workers: ProjectWorkerEntry[];
  caches: Partial<CacheSubscriptionItem>[];
  testWorker?: ReturnType<typeof vi.fn>;
  gradientCi?: boolean;
  memberOf?: string[];
  permissions?: Permission[];
  role?: string | null;
  grants?: TeamGrantEntry[];
  showConfirmDialogs?: boolean;
}) {
  const workersService = {
    getWorkers: vi.fn(() => of(opts.workers)),
    testWorker: opts.testWorker ?? vi.fn(() => of({ ok: true, connected: true, authorized_for_project: true, message: 'ok' })),
    patchWorker: vi.fn(() => of('updated')),
    setWorkerActive: vi.fn(() => of('updated')),
    deleteWorker: vi.fn(() => of('deleted')),
  };
  notify.success.mockClear();
  notify.failure.mockClear();
  confirm.mockReset().mockImplementation((request: ConfirmRequest) => request.action());
  const projects: MockedProjects = {
    getProject: vi.fn(() => of({ id: 'project-uuid', display_name: 'Project' } as never)),
    getSubscribedCaches: vi.fn(() => of(opts.caches.map((cache) => ({ mode: 'ReadWrite', status: 'active', ...cache })))),
  };
  TestBed.configureTestingModule({
    imports: [WorkersComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      { provide: WorkersService, useValue: workersService },
      { provide: ProjectsService, useValue: projects },
      {
        provide: TeamsService,
        useValue: {
          list: () => of((opts.memberOf ?? ['platform']).map((name) => ({ name, display_name: name, role: 'admin' }))),
          projectGrants: () => of(opts.grants ?? []),
          updateProjectGrant: vi.fn(() => of('Team grant updated')),
        },
      },
      { provide: AuthService, useValue: { isAuthenticated: () => true, user: signal({ superuser: false }) } },
      {
        provide: ActivatedRoute,
        useFactory: () =>
          projectRouteStub('demo', opts.access, {
            ...(opts.permissions && { permissions: opts.permissions }),
            ...(opts.role !== undefined && { role: opts.role }),
          }),
      },
      { provide: NotifyService, useValue: notify },
      ...(opts.showConfirmDialogs ? [] : [{ provide: ConfirmService, useValue: { confirm } }]),
      {
        provide: ConfigService,
        useValue: { gradientCiEnabled: opts.gradientCi ?? true, gradientCiUrl: 'https://servers.gradient.ci', createTeam: 'everyone', canCreate: () => true },
      },
    ],
  });
  return TestBed.createComponent(WorkersComponent);
}

async function settled(fixture: ComponentFixture<WorkersComponent>) {
  fixture.detectChanges();
  await fixture.whenStable();
  fixture.detectChanges();
}

function findByText(root: HTMLElement, text: string): HTMLElement | null {
  const target = text.toLowerCase();
  return (Array.from(root.querySelectorAll('button')) as HTMLElement[]).find(
    (el) => (el.textContent ?? '').trim().toLowerCase().includes(target),
  ) ?? null;
}

function menuOf(fixture: ComponentFixture<WorkersComponent>, worker: ProjectWorkerEntry): MenuItem[] {
  return fixture.componentInstance.workerMenus().get(worker.worker_id) ?? [];
}

function itemOf(menu: MenuItem[], label: string): MenuItem | undefined {
  return menu.find((i) => i.label === label);
}

describe('WorkersComponent - live state', () => {
  afterEach(() => vi.useRealTimers());

  it('reloads the workers while the page is open', () => {
    vi.useFakeTimers();
    const fixture = setup({ access: { managed: false, canEdit: true, canTrigger: true }, workers: [workerUnmanaged], caches: [] });
    fixture.detectChanges();
    const getWorkers = TestBed.inject(WorkersService).getWorkers as ReturnType<typeof vi.fn>;
    getWorkers.mockReturnValue(of([{ ...workerUnmanaged, display_name: 'Renamed' }]));
    vi.advanceTimersByTime(15_000);
    fixture.detectChanges();
    const text = (fixture.nativeElement as HTMLElement).textContent ?? '';
    expect(text).toContain('Renamed');
  });
});

describe('WorkersComponent - access gating', () => {
  it('hides worker writes from a role without the manage workers permission', async () => {
    const fixture = setup({
      access: { managed: false, canEdit: true, canTrigger: true },
      permissions: ['viewProject', 'createTask', 'editTask', 'manageProjectSettings'],
      workers: [workerUnmanaged],
      caches: [{ id: 'c', name: 'c' }],
    });
    await settled(fixture);
    expect(findByText(fixture.nativeElement, 'register worker')).toBeNull();
    expect(menuOf(fixture, workerUnmanaged).map((item) => item.label)).toEqual(['Metrics']);
  });

  it('hides Register Worker button under read-only project access', async () => {
    const fixture = setup({ access: { managed: false, canEdit: false, canTrigger: false }, workers: [workerUnmanaged], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    expect(findByText(fixture.nativeElement, 'register worker')).toBeNull();
  });

  it('offers only the metrics in the row menu under read-only project access', async () => {
    const fixture = setup({ access: { managed: false, canEdit: false, canTrigger: false }, workers: [workerUnmanaged], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    expect(menuOf(fixture, workerUnmanaged).map((item) => item.label)).toEqual(['Metrics']);
    expect(fixture.nativeElement.querySelector('[aria-label="Worker actions"]')).not.toBeNull();
  });

  it('hides Register Worker under state-managed project', async () => {
    const fixture = setup({ access: { managed: true, canEdit: true, canTrigger: true }, workers: [], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    expect(findByText(fixture.nativeElement, 'register worker')).toBeNull();
  });

  it('keeps Edit, Test worker and Delete in the row menu, each running its action', async () => {
    const fixture = setup({ access: { managed: false, canEdit: true, canTrigger: true }, workers: [workerUnmanaged], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    const cmp = fixture.componentInstance;
    const rename = vi.spyOn(cmp, 'openRenameDialog').mockImplementation(() => undefined);
    const test = vi.spyOn(cmp, 'fireTest').mockImplementation(() => undefined);
    const remove = vi.spyOn(cmp, 'deleteWorker').mockImplementation(() => undefined);
    const menu = menuOf(fixture, workerUnmanaged);

    itemOf(menu, 'Edit')?.command?.();
    itemOf(menu, 'Test worker')?.command?.();
    itemOf(menu, 'Delete')?.command?.();

    expect(rename).toHaveBeenCalledWith(workerUnmanaged);
    expect(test).toHaveBeenCalledWith(workerUnmanaged);
    expect(remove).toHaveBeenCalledWith(workerUnmanaged);
    expect(itemOf(menu, 'Delete')?.danger).toBe(true);
    expect(findByText(fixture.nativeElement, 'fire test')).toBeNull();
  });

  it('opens the metrics from the first menu item instead of a button on the card, also for viewers', async () => {
    for (const canEdit of [true, false]) {
      const fixture = setup({ access: { managed: false, canEdit, canTrigger: canEdit }, workers: [workerUnmanaged, workerOfTeam], caches: [{ id: 'c', name: 'c' }] });
      await settled(fixture);
      for (const worker of [workerUnmanaged, workerOfTeam]) {
        const [first] = menuOf(fixture, worker);
        expect(first.label).toBe('Metrics');
        expect(String(first.routerLink)).toBe(`/project/demo/workers/${worker.worker_id}/metrics`);
      }
      expect(findByText(fixture.nativeElement, 'metrics')).toBeNull();
      expect((fixture.nativeElement as HTMLElement).querySelector('a[href*="/metrics"]')).toBeNull();
      TestBed.resetTestingModule();
    }
  });

  it('disables Test worker with a reason until the worker is connected', async () => {
    const online = { ...workerUnmanaged, worker_id: 'online', connected: true };
    const fixture = setup({ access: { managed: false, canEdit: true, canTrigger: true }, workers: [workerUnmanaged, online], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    expect(itemOf(menuOf(fixture, workerUnmanaged), 'Test worker')?.disabledReason).toBe('Worker is offline');
    expect(itemOf(menuOf(fixture, online), 'Test worker')?.disabledReason).toBeUndefined();
    expect(itemOf(menuOf(fixture, online), 'Test worker')?.disabled).toBe(false);
  });
});

describe('WorkersComponent - team workers', () => {
  it('renders a team worker read-only with a link to its team', async () => {
    const fixture = setup({
      access: { managed: false, canEdit: true, canTrigger: true },
      workers: [workerOfTeam],
      caches: [{ id: 'c', name: 'c' }],
    });
    await settled(fixture);

    const menu = menuOf(fixture, workerOfTeam);
    expect(String(itemOf(menu, 'Manage on team')?.routerLink)).toBe('/team/platform');
    expect(itemOf(menu, 'Edit')).toBeUndefined();
    expect(itemOf(menu, 'Deactivate')).toBeUndefined();
    expect(itemOf(menu, 'Delete')).toBeUndefined();
  });

  it('names the source of every worker: the project itself or the granted team', async () => {
    const fixture = setup({
      access: { managed: false, canEdit: false, canTrigger: false },
      workers: [workerUnmanaged, workerOfTeam],
      caches: [{ id: 'c', name: 'c' }],
    });
    await settled(fixture);
    const sources = Array.from(fixture.nativeElement.querySelectorAll('[data-testid="worker-source"]')).map((el) =>
      ((el as HTMLElement).textContent ?? '').replace(/\s+/g, ' ').trim(),
    );
    expect(sources[0]).toBe('Project worker');
    expect(sources[1]).toContain('Via');
    expect(sources[1]).toContain('Platform Team');
    expect(sources[1]).toContain('(Workers)');
    expect(fixture.nativeElement.querySelectorAll('[data-testid="worker-source"] gr-entity-name').length).toBe(1);
  });

  it('lists a team granted without workers and enables its workers', async () => {
    const fixture = setup({
      access: { managed: false, canEdit: true, canTrigger: true },
      workers: [workerUnmanaged],
      caches: [{ id: 'c', name: 'c' }],
      grants: [{ team: 'platform', display_name: 'Platform Team', role: 'Write', users: true, workers: false, pending: false }],
    });
    await settled(fixture);
    const root = fixture.nativeElement as HTMLElement;
    const row = root.querySelector<HTMLElement>('[data-testid="team-grant-without-workers"]')!;
    expect(row.textContent?.replace(/\s+/g, ' ')).toContain('No workers: Platform Team');
    expect(root.textContent).not.toContain('No teams');

    const teams = TestBed.inject(TeamsService) as unknown as { updateProjectGrant: ReturnType<typeof vi.fn> };
    const getWorkers = TestBed.inject(WorkersService).getWorkers as ReturnType<typeof vi.fn>;
    buttonsLabelled(row, 'Enable')[0].click();
    await settled(fixture);

    expect(teams.updateProjectGrant).toHaveBeenCalledWith('demo', 'platform', { workers: true });
    expect(notify.success).toHaveBeenCalledWith('Team workers saved');
    expect(getWorkers).toHaveBeenCalledTimes(2);
    expect(root.querySelector('[data-testid="team-grant-without-workers"]')).toBeNull();
  });

  it('says no "No teams" on a project without team grants', async () => {
    const fixture = setup({ access: { managed: false, canEdit: true, canTrigger: true }, workers: [], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    const text = (fixture.nativeElement as HTMLElement).textContent ?? '';
    expect(text).not.toContain('No teams');
    expect(text).toContain("Grant a team to run this project's builds on the team's workers.");
  });

  it('shows a team granted without workers to viewers without Enable and never says No teams', async () => {
    const fixture = setup({
      access: { managed: false, canEdit: false, canTrigger: false },
      workers: [],
      caches: [{ id: 'c', name: 'c' }],
      grants: [{ team: 'platform', display_name: 'Platform Team', role: 'Write', users: true, workers: false, pending: false }],
    });
    await settled(fixture);
    const row = fixture.nativeElement.querySelector('[data-testid="team-grant-without-workers"]') as HTMLElement;
    expect(row).not.toBeNull();
    expect(buttonsLabelled(row, 'Enable')).toHaveLength(0);
    expect((fixture.nativeElement as HTMLElement).textContent).not.toContain('No teams');
  });

  it('offers no team link to a viewer outside the team, whose team page would not load', async () => {
    const fixture = setup({
      access: { managed: false, canEdit: true, canTrigger: true },
      workers: [workerOfTeam],
      caches: [{ id: 'c', name: 'c' }],
      memberOf: [],
    });
    await settled(fixture);

    expect(itemOf(menuOf(fixture, workerOfTeam), 'Manage on team')).toBeUndefined();
  });

  it('keeps Deactivate usable on a worker in a managed project, since state restores it on restart', async () => {
    const fixture = setup({
      access: { managed: true, canEdit: true, canTrigger: true },
      workers: [workerUnmanaged],
      caches: [{ id: 'c', name: 'c' }],
    });
    await settled(fixture);
    const menu = menuOf(fixture, workerUnmanaged);
    expect(itemOf(menu, 'Deactivate')?.disabled).toBe(false);
    expect(itemOf(menu, 'Edit')).toBeUndefined();
    expect(itemOf(menu, 'Delete')).toBeUndefined();
    expect(menu.map((item) => item.label ?? 'separator')).toEqual(['Metrics', 'separator', 'View', 'Deactivate', 'Test worker']);
  });

  it('fireTest calls the service and surfaces the result via a toast', async () => {
    const testWorker = vi.fn(() => of({ ok: true, connected: true, authorized_for_project: true, message: 'reachable' }));
    const fixture = setup({
      access: { managed: false, canEdit: true, canTrigger: true },
      workers: [workerOfTeam],
      caches: [{ id: 'c', name: 'c' }],
      testWorker,
    });
    await settled(fixture);
    const cmp = fixture.componentInstance;
    const addSpy = vi.spyOn(cmp['messageService'], 'add');

    cmp.fireTest(workerOfTeam);

    expect(testWorker).toHaveBeenCalledWith('demo', workerOfTeam.worker_id);
    expect(cmp.testingId()).toBeNull();
    expect(addSpy).toHaveBeenCalledWith(
      expect.objectContaining({ severity: 'success', detail: 'reachable' }),
    );
  });
});

describe('WorkersComponent - worker cards', () => {
  it('shows the Gradient.CI connection and every registered worker as the same worker card', async () => {
    const fixture = setup({ access: writable, workers: [gciRegistration, workerUnmanaged, workerOfTeam], caches });
    await settled(fixture);
    const cards = (fixture.nativeElement as HTMLElement).querySelectorAll('app-worker-card-list > app-worker-card');
    expect(Array.from(cards).map((card) => card.querySelector('.worker-name-cell')?.textContent?.trim())).toEqual([
      'Gradient.CI Servers',
      'Builder',
      'Team worker',
    ]);
  });

  it('hides the last connection failure from viewers who cannot edit workers', async () => {
    const fixture = setup({ access: { managed: false, canEdit: false, canTrigger: false }, workers: [gciRegistration], caches });
    await settled(fixture);
    expect(entry(fixture)!.textContent).not.toContain('401 unknown worker id or wrong token');
  });
});

function buttonsLabelled(root: Element, label: string): HTMLButtonElement[] {
  return (Array.from(root.querySelectorAll('button')) as HTMLButtonElement[]).filter(
    (b) => b.querySelector('.gr-button__label')?.textContent?.trim() === label,
  );
}

function entry(fixture: ComponentFixture<WorkersComponent>): HTMLElement | null {
  return (fixture.nativeElement as HTMLElement).querySelector('[data-testid="gradient-ci-entry"]');
}

const gciRegistration: ProjectWorkerEntry = {
  worker_id: 'g1',
  display_name: 'Gradient.CI Servers',
  registered_at: '2026-01-01T00:00:00',
  active: true,
  gradient_ci: true,
  connected: false,
  last_error: {
    reason: '401 unknown worker id or wrong token',
    at: '2026-10-02T12:00:00',
    direction: 'outbound',
    before_auth: false,
  },
  enable_network: true,
  enable_secrets: false,
  enable_exec: false,
  enable_eval: true,
  enable_build: true,
  can_manage_workers: false,
  max_added_workers: 50,
  requested_by_admin: false,
};

const gciTeam: ProjectWorkerEntry = { ...gciRegistration, worker_id: 'g2', team: 'platform', team_display_name: 'Platform Team', last_error: undefined };
const writable: AccessState = { managed: false, canEdit: true, canTrigger: true };
const caches = [{ id: 'c', name: 'c' }];

describe('WorkersComponent - Gradient.CI Servers entry', () => {
  it('offers Connect when nothing is connected', async () => {
    const fixture = setup({ access: writable, workers: [], caches });
    await settled(fixture);
    expect(buttonsLabelled(entry(fixture)!, 'Connect').length).toBe(1);
  });

  it('hides Connect on a state-managed project, like Register Worker', async () => {
    const fixture = setup({ access: { ...writable, managed: true }, workers: [], caches });
    await settled(fixture);
    expect(buttonsLabelled(entry(fixture)!, 'Connect').length).toBe(0);
  });

  it('shows a project connection with its offline reason and Disconnect', async () => {
    const fixture = setup({ access: writable, workers: [gciRegistration], caches });
    await settled(fixture);
    expect(entry(fixture)!.textContent).toContain('401 unknown worker id or wrong token');
    expect(itemOf(menuOf(fixture, gciRegistration), 'Disconnect')).toBeDefined();
    expect(itemOf(menuOf(fixture, gciRegistration), 'Delete')).toBeUndefined();
  });

  it('shows a connection of a granted team as coming from that team', async () => {
    const fixture = setup({ access: writable, workers: [gciTeam], caches });
    await settled(fixture);
    expect(entry(fixture)!.textContent).toContain('Via Platform Team');
    expect(entry(fixture)!.querySelector('gr-entity-name')?.getAttribute('title')).toBe('Platform Team (platform)');
    expect(entry(fixture)!.querySelector('.allowed-capability-chip')).not.toBeNull();
    const menu = menuOf(fixture, gciTeam);
    expect(itemOf(menu, 'Disconnect')).toBeUndefined();
    expect(itemOf(menu, 'Edit')).toBeUndefined();
    expect(itemOf(menu, 'Deactivate')).toBeUndefined();
  });

  it('switches a project connection off and on like a registered worker', async () => {
    const fixture = setup({ access: writable, workers: [{ ...gciRegistration, active: false }], caches });
    await settled(fixture);
    const workers = TestBed.inject(WorkersService) as unknown as { setWorkerActive: ReturnType<typeof vi.fn> };

    itemOf(menuOf(fixture, gciRegistration), 'Activate')!.command!();

    expect(workers.setWorkerActive).toHaveBeenCalledWith('demo', 'g1', true);
  });

  it('saves what a project connection is allowed from its Edit dialog', async () => {
    const fixture = setup({ access: writable, workers: [gciRegistration], caches });
    await settled(fixture);
    const workers = TestBed.inject(WorkersService) as unknown as { patchWorker: ReturnType<typeof vi.fn> };
    expect(entry(fixture)!.querySelector('.allowed-capability-chip')).not.toBeNull();

    itemOf(menuOf(fixture, gciRegistration), 'Edit')!.command!();
    fixture.detectChanges();
    const dialog = document.querySelector('.gr-dialog')!;
    expect(dialog.querySelector('#rename-name')).toBeNull();
    Array.from(dialog.querySelectorAll('gr-allowed-capabilities button'))
      .find((b) => b.textContent?.includes('secrets'))!
      .dispatchEvent(new Event('click'));
    buttonsLabelled(dialog, 'Save')[0].click();

    expect(workers.patchWorker).toHaveBeenCalledWith('demo', 'g1', { enable_secrets: true });
  });

  it('saves the switch and maximum of a project connection from its Edit dialog', async () => {
    const fixture = setup({ access: writable, workers: [gciRegistration], caches });
    await settled(fixture);
    const workers = TestBed.inject(WorkersService) as unknown as { patchWorker: ReturnType<typeof vi.fn> };

    itemOf(menuOf(fixture, gciRegistration), 'Edit')!.command!();
    await settled(fixture);
    const dialog = document.querySelector('.gr-dialog')!;
    expect(dialog.querySelector('#worker-edit-max-added-workers')).toBeNull();
    dialog.querySelector<HTMLInputElement>('#worker-edit-can-manage-workers')!.click();
    await settled(fixture);
    const max = dialog.querySelector<HTMLInputElement>('#worker-edit-max-added-workers')!;
    max.value = '3';
    max.dispatchEvent(new Event('input'));
    buttonsLabelled(dialog, 'Save')[0].click();

    expect(workers.patchWorker).toHaveBeenCalledWith('demo', 'g1', { can_manage_workers: true, max_added_workers: 3 });
  });

  it('links to the Gradient.CI site only while connected', async () => {
    const link = (fixture: ComponentFixture<WorkersComponent>) =>
      entry(fixture)!.querySelector('a[href="https://servers.gradient.ci"]');
    const connected = setup({ access: writable, workers: [gciRegistration], caches });
    await settled(connected);
    expect(link(connected)?.getAttribute('target')).toBe('_blank');

    TestBed.resetTestingModule();
    const offered = setup({ access: writable, workers: [], caches });
    await settled(offered);
    expect(link(offered)).toBeNull();
  });

  it('hides the entry when the option is off and nothing is connected', async () => {
    const fixture = setup({ access: writable, workers: [], caches, gradientCi: false });
    await settled(fixture);
    expect(entry(fixture)).toBeNull();
  });

  it('keeps an existing connection listed when the option is off', async () => {
    const fixture = setup({ access: writable, workers: [gciRegistration], caches, gradientCi: false });
    await settled(fixture);
    expect(itemOf(menuOf(fixture, gciRegistration), 'Disconnect')).toBeDefined();
    expect(buttonsLabelled(entry(fixture)!, 'Connect').length).toBe(0);
  });

  it('shows the state but no Connect to read-only members', async () => {
    const fixture = setup({ access: { managed: false, canEdit: false, canTrigger: false }, workers: [], caches });
    await settled(fixture);
    expect(entry(fixture)).not.toBeNull();
    expect(buttonsLabelled(entry(fixture)!, 'Connect').length).toBe(0);
  });

  it('shows the last failure under an offline registered worker', async () => {
    const offline: ProjectWorkerEntry = {
      ...workerUnmanaged,
      last_error: {
        reason: 'dial timed out after 10 s',
        at: '2026-10-02T12:00:00',
        direction: 'outbound',
        before_auth: false,
      },
    };
    const fixture = setup({ access: writable, workers: [offline], caches });
    await settled(fixture);
    expect((fixture.nativeElement as HTMLElement).textContent).toContain('dial timed out after 10 s');
  });
});

describe('WorkersComponent - load errors', () => {
  it('shows a failed load as an error, never as the empty state and loads again on Try Again', async () => {
    const fixture = setup({ access: { managed: false, canEdit: true, canTrigger: true }, workers: [], caches: [], gradientCi: false });
    const service = TestBed.inject(WorkersService) as unknown as { getWorkers: () => unknown };
    service.getWorkers = () => throwError(() => new Error('database is down'));
    await settled(fixture);
    const root = fixture.nativeElement as HTMLElement;
    expect(root.textContent).toContain('Failed to load workers');
    expect(root.textContent).toContain('database is down');
    expect(root.textContent).not.toContain('No workers registered');

    service.getWorkers = () => of([]);
    root.querySelector<HTMLButtonElement>('.gr-load-state__error button')!.click();
    await settled(fixture);
    expect(root.textContent).not.toContain('Failed to load workers');
  });

  it('shows a visitor outside the project no access and asks the server nothing', async () => {
    const fixture = setup({ access: { managed: false, canEdit: false, canTrigger: false }, workers: [], caches: [], gradientCi: false, permissions: [], role: null });
    const service = TestBed.inject(WorkersService) as unknown as { getWorkers: ReturnType<typeof vi.fn> };
    await settled(fixture);
    const root = fixture.nativeElement as HTMLElement;
    expect(root.textContent).toContain('No access');
    expect(root.textContent).toContain('Only the members of this project can view this.');
    expect(root.textContent).not.toContain('Try Again');
    expect(root.querySelector('app-team-grants')).toBeNull();
    expect(service.getWorkers).not.toHaveBeenCalled();
  });
});

describe('WorkersComponent - write failures', () => {
  const writable: AccessState = { managed: false, canEdit: true, canTrigger: true };

  it('asks before deleting a worker, naming it, then confirms the deletion', async () => {
    const fixture = setup({ access: writable, workers: [workerUnmanaged], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    const workers = TestBed.inject(WorkersService) as unknown as { deleteWorker: ReturnType<typeof vi.fn> };
    fixture.componentInstance.deleteWorker(workerUnmanaged);
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ title: 'Delete worker', target: 'Builder' }));
    expect(workers.deleteWorker).toHaveBeenCalledWith('demo', 'w1');
    expect(notify.success).toHaveBeenCalledWith('Worker deleted');
  });

  it('sends no delete when the confirmation is cancelled', async () => {
    const fixture = setup({ access: writable, workers: [workerUnmanaged], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    confirm.mockImplementation(() => EMPTY);
    const workers = TestBed.inject(WorkersService) as unknown as { deleteWorker: ReturnType<typeof vi.fn> };
    fixture.componentInstance.deleteWorker(workerUnmanaged);
    expect(workers.deleteWorker).not.toHaveBeenCalled();
  });

  it('reports a failed deactivate instead of logging it', async () => {
    const fixture = setup({ access: writable, workers: [workerUnmanaged], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    const failure = new ApiError('The server failed to process the request. Try again later.', 500);
    const workers = TestBed.inject(WorkersService) as unknown as { setWorkerActive: ReturnType<typeof vi.fn> };
    workers.setWorkerActive.mockReturnValue(throwError(() => failure));
    const cmp = fixture.componentInstance;

    cmp.requestToggleWorker(workerUnmanaged);
    expect(notify.failure).toHaveBeenCalledWith('Worker deactivation failed', failure);
    expect(cmp.togglingId()).toBeNull();
  });

  it('keeps a failed edit inside the open Edit Worker dialog', async () => {
    const fixture = setup({ access: writable, workers: [workerUnmanaged], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    const workers = TestBed.inject(WorkersService) as unknown as { patchWorker: ReturnType<typeof vi.fn> };
    workers.patchWorker.mockReturnValue(throwError(() => new ApiError('Name is already used by another worker', 409)));
    const cmp = fixture.componentInstance;

    cmp.openRenameDialog(workerUnmanaged);
    fixture.detectChanges();
    cmp.newName = 'Renamed';
    cmp.confirmRename();
    fixture.detectChanges();

    const dialog = document.querySelector('.gr-dialog')!;
    expect(dialog.querySelector('gr-message-banner')?.textContent).toContain('Name is already used by another worker');
    expect(cmp.showRenameDialog()).toBe(true);

    cmp.cancelRename();
    cmp.openRenameDialog(workerUnmanaged);
    fixture.detectChanges();
    expect(document.querySelector('.gr-dialog gr-message-banner')).toBeNull();
  });

  it('keeps the deactivate dialog open while it runs and shows a failure inside it', async () => {
    const live = {
      capabilities: { network: true, secrets: true, exec: false, eval: true, build: true, federate: false },
      architectures: [], system_features: [], max_concurrent_builds: 1, assigned_job_count: 0, draining: false,
    } as unknown as ProjectWorkerEntry['live'];
    const connected = { ...workerUnmanaged, live };
    const fixture = setup({ access: writable, workers: [connected], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    const pending = new Subject<string>();
    const workers = TestBed.inject(WorkersService) as unknown as { setWorkerActive: ReturnType<typeof vi.fn> };
    workers.setWorkerActive.mockReturnValue(pending);
    const cmp = fixture.componentInstance;

    cmp.requestToggleWorker(connected);
    fixture.detectChanges();
    const dialog = document.querySelector('.gr-dialog')!;
    buttonsLabelled(dialog, 'Deactivate')[0].click();
    fixture.detectChanges();
    buttonsLabelled(dialog, 'Deactivate')[0].click();
    dialog.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }));
    fixture.detectChanges();
    expect(workers.setWorkerActive).toHaveBeenCalledTimes(1);
    expect(cmp.showToggleWarningDialog()).toBe(true);

    pending.error(new ApiError('Worker has running jobs', 409));
    fixture.detectChanges();
    expect(dialog.querySelector('gr-message-banner')?.textContent).toContain('Worker has running jobs');
    expect(cmp.showToggleWarningDialog()).toBe(true);
    expect(notify.failure).not.toHaveBeenCalled();
  });

  it('keeps the Gradient.CI disconnect dialog open while it runs and shows a failure inside it', async () => {
    const fixture = setup({ access: writable, workers: [gciRegistration], caches });
    await settled(fixture);
    const pending = new Subject<string>();
    const workers = TestBed.inject(WorkersService) as unknown as { deleteWorker: ReturnType<typeof vi.fn> };
    workers.deleteWorker.mockReturnValue(pending);
    const cmp = fixture.componentInstance;

    itemOf(menuOf(fixture, gciRegistration), 'Disconnect')!.command!();
    fixture.detectChanges();
    const dialog = document.querySelector('.gr-dialog')!;
    buttonsLabelled(dialog, 'Disconnect')[0].click();
    fixture.detectChanges();
    buttonsLabelled(dialog, 'Disconnect')[0].click();
    (document.querySelector('.gr-dialog-backdrop') as HTMLElement).click();
    fixture.detectChanges();
    expect(workers.deleteWorker).toHaveBeenCalledTimes(1);
    expect(cmp.showGradientCiDisconnect()).toBe(true);

    pending.error(new ApiError('Worker is still building', 409));
    fixture.detectChanges();
    expect(dialog.querySelector('gr-message-banner')?.textContent).toContain('Worker is still building');
    expect(cmp.showGradientCiDisconnect()).toBe(true);
  });
});

describe('WorkersComponent - register and edit validation', () => {
  const writable: AccessState = { managed: false, canEdit: true, canTrigger: true };

  const errors = (dialog: Element) =>
    Array.from(dialog.querySelectorAll('.field-error')).map((e) => e.textContent?.trim() ?? '');

  it('registers through the shared dialog for this project and reloads the list', async () => {
    const fixture = setup({ access: writable, workers: [workerUnmanaged], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    const workers = TestBed.inject(WorkersService) as unknown as { getWorkers: ReturnType<typeof vi.fn> };
    const registerWorker = vi.fn(() =>
      of({ id: 'w9', name: 'Builder', url: '', peer_id: 'project-uuid', token: 'generated', nixos_configuration: 'services.gradient.worker = {};' }),
    );
    Object.assign(TestBed.inject(WorkersService), { registerWorker });
    findByText(fixture.nativeElement, 'Register Worker')!.click();
    await settled(fixture);
    const name = document.querySelector<HTMLInputElement>('#register-worker-display-name')!;
    name.value = 'Builder';
    name.dispatchEvent(new Event('input'));
    await settled(fixture);
    buttonsLabelled(document.querySelector('.gr-dialog')!, 'Register')[0].click();
    await settled(fixture);

    expect(fixture.nativeElement.querySelector('app-register-worker-dialog')).not.toBeNull();
    expect(registerWorker).toHaveBeenCalledWith('demo', expect.objectContaining({ display_name: 'Builder' }));
    expect(workers.getWorkers).toHaveBeenCalledTimes(2);
    expect(document.querySelector<HTMLInputElement>('.gr-dialog gr-copy-field input')?.value).toBe('project-uuid:generated');
  });

  it('closes the Edit Worker dialog without a request when nothing changed', async () => {
    const fixture = setup({ access: writable, workers: [workerUnmanaged], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    const workers = TestBed.inject(WorkersService) as unknown as { patchWorker: ReturnType<typeof vi.fn> };
    const cmp = fixture.componentInstance;
    cmp.openRenameDialog(workerUnmanaged);
    cmp.confirmRename();
    expect(workers.patchWorker).not.toHaveBeenCalled();
    expect(cmp.showRenameDialog()).toBe(false);
  });

  it('refuses an empty worker name in the Edit Worker dialog', async () => {
    const fixture = setup({ access: writable, workers: [workerUnmanaged], caches: [{ id: 'c', name: 'c' }] });
    await settled(fixture);
    const workers = TestBed.inject(WorkersService) as unknown as { patchWorker: ReturnType<typeof vi.fn> };
    const cmp = fixture.componentInstance;
    cmp.openRenameDialog(workerUnmanaged);
    await settled(fixture);
    cmp.newName = ' ';
    cmp.confirmRename();
    await settled(fixture);
    expect(errors(document.querySelector('.gr-dialog')!)).toEqual(['Enter a worker name.']);
    expect(workers.patchWorker).not.toHaveBeenCalled();
  });
});

describe('WorkersComponent - workers added by a proxy', () => {
  const live = {
    capabilities: {}, architectures: [], system_features: [], max_concurrent_builds: 4, assigned_job_count: 1, draining: false,
  } as unknown as NonNullable<ProjectWorkerEntry['live']>;
  const proxy: ProjectWorkerEntry = { ...workerUnmanaged, worker_id: 'p1', display_name: 'Proxy', connected: true, can_manage_workers: true };
  const addedBy = (from: ProjectWorkerEntry, worker_id: string, overrides: Partial<ProjectWorkerEntry> = {}): ProjectWorkerEntry => ({
    ...from, worker_id, display_name: `VM ${worker_id}`, can_manage_workers: false, live, via: { worker_id: from.worker_id, display_name: from.display_name }, ...overrides,
  });
  const cards = (fixture: ComponentFixture<WorkersComponent>) =>
    Array.from((fixture.nativeElement as HTMLElement).querySelectorAll<HTMLElement>('app-worker-card-list:not(.is-nested) > app-worker-card'));
  const names = (root: Element) =>
    Array.from(root.querySelectorAll('.is-nested > app-worker-card .worker-name-cell')).map((name) => name.textContent?.trim());
  const patchWorker = () => (TestBed.inject(WorkersService) as unknown as { patchWorker: ReturnType<typeof vi.fn> }).patchWorker;
  const drainButton = (root: Element) => root.querySelector<HTMLButtonElement>('app-worker-drain-button button');

  async function show(workers: ProjectWorkerEntry[], opts: { access?: AccessState; showConfirmDialogs?: boolean } = {}) {
    const fixture = setup({ access: writable, caches, workers, ...opts });
    await settled(fixture);
    return fixture;
  }

  async function switchOffAddingWorkers(fixture: ComponentFixture<WorkersComponent>) {
    fixture.componentInstance.openRenameDialog(proxy);
    await settled(fixture);
    const edit = document.querySelector('.gr-dialog')!;
    edit.querySelector<HTMLInputElement>('#worker-edit-can-manage-workers')!.click();
    await settled(fixture);
    buttonsLabelled(edit, 'Save')[0].click();
    await settled(fixture);
  }

  it('shows them inside the card of their proxy, with Drain as their only action', async () => {
    const fixture = await show([proxy, addedBy(proxy, 'a1'), workerUnmanaged]);
    expect(cards(fixture)).toHaveLength(2);
    expect(cards(fixture)[0].textContent).toContain('proxy \u00b7 1 worker');
    expect(names(cards(fixture)[0])).toEqual(['VM a1']);
    const added = cards(fixture)[0].querySelector('.is-nested > app-worker-card')!;
    expect(Array.from(added.querySelectorAll('button')).map((b) => b.getAttribute('aria-label'))).toEqual(['Drain VM a1']);
    expect(fixture.componentInstance.workerMenus().has('a1')).toBe(false);
  });

  it('shows a worker on its own when its proxy is not in the list, still without a menu', async () => {
    const fixture = await show([addedBy(proxy, 'a1')]);
    expect(cards(fixture)[0].querySelector('.worker-source')?.textContent).toContain('via Proxy');
    expect(cards(fixture)[0].querySelector('[aria-label="Worker actions"]')).toBeNull();
    expect(drainButton(cards(fixture)[0])).not.toBeNull();
  });

  it('says 0 workers on a proxy without any and nothing on a plain worker', async () => {
    const fixture = await show([proxy, workerUnmanaged]);
    expect(cards(fixture)[0].textContent).toContain('proxy \u00b7 0 workers');
    expect(cards(fixture)[1].textContent).not.toContain('proxy');
  });

  it('keeps the workers of the Gradient.CI connection inside its entry', async () => {
    const connection = { ...gciRegistration, connected: true };
    const fixture = await show([workerUnmanaged, connection, addedBy(connection, 'a1')]);
    expect(names(entry(fixture)!)).toEqual(['VM a1']);
    expect(cards(fixture)[0]).toBe(entry(fixture));
  });

  it('drains and undrains by the ID of the added worker', async () => {
    const fixture = await show([proxy, addedBy(proxy, 'a1')]);
    drainButton(fixture.nativeElement)!.click();
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ title: 'Worker Drain', target: 'VM a1' }));
    expect(patchWorker()).toHaveBeenCalledWith('demo', 'a1', { draining: true });
    expect(notify.success).toHaveBeenCalledWith('Drain started');

    TestBed.resetTestingModule();
    const draining = await show([proxy, addedBy(proxy, 'a1', { requested_by_admin: true, live: { ...live, draining: true } })]);
    drainButton(draining.nativeElement)!.click();
    expect(confirm).not.toHaveBeenCalled();
    expect(patchWorker()).toHaveBeenCalledWith('demo', 'a1', { draining: false });
    expect(notify.success).toHaveBeenCalledWith('Drain stopped');
  });

  it('offers no drain to viewers or below the proxy of a team, which the server refuses here', async () => {
    const viewer = await show([proxy, addedBy(proxy, 'a1')], { access: { managed: false, canEdit: false, canTrigger: false } });
    expect(drainButton(viewer.nativeElement)).toBeNull();

    TestBed.resetTestingModule();
    const teamProxy = { ...proxy, team: 'platform', team_display_name: 'Platform Team' };
    const ofTeam = await show([teamProxy, addedBy(teamProxy, 'a1')]);
    expect(names(cards(ofTeam)[0])).toEqual(['VM a1']);
    expect(drainButton(ofTeam.nativeElement)).toBeNull();
  });

  it('shows why the server refused a drain inside the confirmation and why it refused to stop one', async () => {
    const refusal = new ApiError('Drain the worker in the Team area or the Admin area.', 409);
    const fixture = await show([proxy, addedBy(proxy, 'a1')], { showConfirmDialogs: true });
    const dialogs = TestBed.createComponent(ConfirmDialogComponent);
    patchWorker().mockReturnValue(throwError(() => refusal));
    drainButton(fixture.nativeElement)!.click();
    dialogs.detectChanges();
    buttonsLabelled(document.querySelector('.gr-dialog')!, 'Drain')[0].click();
    dialogs.detectChanges();
    expect(document.querySelector('.gr-dialog')?.textContent).toContain(refusal.message);

    TestBed.resetTestingModule();
    const draining = await show([proxy, addedBy(proxy, 'a1', { requested_by_admin: true })]);
    patchWorker().mockReturnValue(throwError(() => refusal));
    drainButton(draining.nativeElement)!.click();
    expect(notify.failure).toHaveBeenCalledWith('Failed to stop drain', refusal);
    expect(draining.componentInstance.stoppingDrainId()).toBeNull();
  });

  it('asks before the switch disconnects the workers and returns to the edit dialog on Cancel', async () => {
    const fixture = await show([proxy, addedBy(proxy, 'a1'), addedBy(proxy, 'a2')], { showConfirmDialogs: true });
    const dialogs = TestBed.createComponent(ConfirmDialogComponent);
    await switchOffAddingWorkers(fixture);
    dialogs.detectChanges();
    const confirmation = Array.from(document.querySelectorAll('.gr-dialog')).at(-1)!;
    expect(confirmation.textContent).toContain('All workers of this proxy (2) disconnect at once');
    buttonsLabelled(confirmation, 'Cancel')[0].click();
    dialogs.detectChanges();
    await settled(fixture);
    expect(patchWorker()).not.toHaveBeenCalled();
    expect(fixture.componentInstance.showRenameDialog()).toBe(true);

    buttonsLabelled(document.querySelector('.gr-dialog')!, 'Save')[0].click();
    dialogs.detectChanges();
    buttonsLabelled(Array.from(document.querySelectorAll('.gr-dialog')).at(-1)!, 'Save and Disconnect')[0].click();
    await settled(fixture);
    expect(patchWorker()).toHaveBeenCalledWith('demo', 'p1', { can_manage_workers: false });
    expect(fixture.componentInstance.showRenameDialog()).toBe(false);
  });

  it('saves the switch without a question while the proxy has no workers', async () => {
    const fixture = await show([proxy]);
    await switchOffAddingWorkers(fixture);
    expect(confirm).not.toHaveBeenCalled();
    expect(patchWorker()).toHaveBeenCalledWith('demo', 'p1', { can_manage_workers: false });
  });
});
