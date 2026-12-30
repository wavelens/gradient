/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { EVERY_PERMISSION } from '@core/resolvers/access-route.testing';
import type { CacheSubscriptionItem, ProjectReadinessResponse, ProjectResponse } from '@core/models';
import { ProjectGitRepositoryService } from '@core/services/project-git-repository.service';
import { ProjectsService } from '@core/services/projects.service';
import { TeamsService } from '@core/services/teams.service';
import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { NEVER, Observable, of, throwError } from 'rxjs';
import { ProjectDetailComponent } from './project-detail.component';
import { AuthService } from '@core/services/auth.service';
import { StarsService } from '@core/services/stars.service';
import { TasksService } from '@core/services/tasks.service';
import { By } from '@angular/platform-browser';
import { StarButtonComponent } from '@shared/ui';

const NO_TASKS = { items: [], total: 0, page: 1 };
const MISSING_CACHE: ProjectReadinessResponse = {
  ready: false,
  workers: { ready: true, registered: 1, teams: [], teams_granted_without_workers: [], teams_you_can_grant: [] },
  cache: { ready: false, subscriptions: [] },
  repository: { status: 'unchecked', tasks: [] },
};

function render(
  authenticated: boolean,
  getTasks: () => Observable<unknown> = () => of(NO_TASKS),
  access: Partial<ProjectResponse> = { role: 'Admin', permissions: EVERY_PERMISSION },
  subscribedCaches: CacheSubscriptionItem[] = [],
  superuser = false,
) {
  const starred = vi.fn(() => of(true));
  const tasks = vi.fn(getTasks);
  const getSubscribedCaches = vi.fn(() => of(subscribedCaches));
  const getProjectReadiness = vi.fn(() => of(MISSING_CACHE));
  TestBed.configureTestingModule({
    imports: [ProjectDetailComponent],
    providers: [
      provideRouter([]),
      {
        provide: ActivatedRoute,
        useValue: {
          snapshot: {
            paramMap: convertToParamMap({ project: 'acme' }),
            data: { projectAccess: { project: { name: 'acme', display_name: 'Acme', description: '', ...access } } },
          },
        },
      },
      { provide: AuthService, useValue: { isAuthenticated: () => authenticated, user: () => (authenticated ? { superuser } : null) } },
      { provide: TasksService, useValue: { getTasks: tasks } },
      { provide: StarsService, useValue: { starred, set: () => of(true) } },
      { provide: ProjectsService, useValue: { getSubscribedCaches, getProjectReadiness, getProject: () => NEVER, listPublishedChannels: () => of([]) } },
      { provide: TeamsService, useValue: {} },
      { provide: ProjectGitRepositoryService, useValue: { list: () => of([]) } },
    ],
  });
  const fixture = TestBed.createComponent(ProjectDetailComponent);
  fixture.detectChanges();
  return { root: fixture.nativeElement as HTMLElement, starred, tasks, fixture, getSubscribedCaches, getProjectReadiness };
}

describe('ProjectDetailComponent subscribed caches', () => {
  const caches: CacheSubscriptionItem[] = [
    { id: 'c1', name: 'main', display_name: 'Main', public: true, mode: 'ReadWrite', status: 'active', managed: false, sign_outputs: true, approvers: [] },
    { id: 'c2', name: 'research', display_name: 'Research', public: true, mode: 'ReadOnly', status: 'active', managed: false, sign_outputs: false, approvers: [] },
    { id: 'c3', name: 'waiting', display_name: 'Waiting', public: true, mode: 'ReadWrite', status: 'pending', managed: false, sign_outputs: true, approvers: [] },
  ];

  it('names the active caches in the header and links to the cache subscriptions', () => {
    const { root } = render(true, undefined, undefined, caches);
    const line = root.querySelector<HTMLAnchorElement>('a[slot="meta"]')!;
    expect(line.textContent?.trim()).toBe('Caches: Main, Research');
    expect(line.getAttribute('href')).toBe('/project/acme/caches');
  });

  it('warns on a private project about the public caches that its builds go to', () => {
    const { root } = render(true, undefined, { role: 'View', permissions: ['viewProject'], public: false }, caches);
    const warning = root.querySelector('[data-testid="public-cache-warning"]')!;
    expect(warning.textContent?.replace(/\s+/g, ' ').trim()).toContain('Anyone can download the builds of this private project. Public cache: Main');
    expect(warning.querySelectorAll('a')).toHaveLength(1);
    expect(warning.querySelector('a')?.getAttribute('href')).toBe('/caches/main');
  });

  it('shows no public cache warning for a public project or a private cache', () => {
    expect(render(true, undefined, { role: 'Admin', permissions: EVERY_PERMISSION, public: true }, caches).root.querySelector('[data-testid="public-cache-warning"]')).toBeNull();
    TestBed.resetTestingModule();
    const privateCaches = caches.map((cache) => ({ ...cache, public: false }));
    expect(render(true, undefined, { role: 'Admin', permissions: EVERY_PERMISSION, public: false }, privateCaches).root.querySelector('[data-testid="public-cache-warning"]')).toBeNull();
  });

  it('asks nothing for a visitor without a role and shows neither cache line nor readiness', () => {
    const { root, getSubscribedCaches, getProjectReadiness } = render(false, undefined, { role: null, permissions: [] }, caches);
    expect(getSubscribedCaches).not.toHaveBeenCalled();
    expect(getProjectReadiness).not.toHaveBeenCalled();
    expect(root.querySelector('a[slot="meta"]')).toBeNull();
    expect(root.querySelector('gr-project-readiness-card')).toBeNull();
  });
});

describe('ProjectDetailComponent readiness', () => {
  it('shows members the readiness card, also while the project has no tasks', () => {
    const { root, getProjectReadiness } = render(true);
    expect(getProjectReadiness).toHaveBeenCalledWith('acme');
    expect(root.querySelector('gr-project-readiness-card')).not.toBeNull();
    expect(root.querySelector('[data-testid="readiness-cache"]')?.textContent).toContain('None writable');
    expect(root.querySelector('gr-load-state gr-empty-state app-add-repository')).not.toBeNull();
    expect(root.querySelector('[data-testid="no-cache-banner"]')).toBeNull();
  });

  it('offers the cache fix only to members with the permission for it', () => {
    const subscribeLink = (root: HTMLElement) => root.querySelector('[data-testid="readiness-cache"] a[grButton]');
    expect(subscribeLink(render(true).root)?.getAttribute('href')).toBe('/project/acme/caches');
    TestBed.resetTestingModule();
    expect(subscribeLink(render(true, undefined, { role: 'View', permissions: ['viewProject'] }).root)).toBeNull();
  });
});

describe('ProjectDetailComponent task cards', () => {
  it('draws one task card per task', () => {
    const task = (name: string) => ({ id: name, name, display_name: name, description: '', active: true, recent_evaluations: [] });
    const { root } = render(true, () => of({ items: [task('on'), task('off')], total: 2, page: 1 }));
    expect(root.querySelectorAll('app-task-card')).toHaveLength(2);
  });

  describe('latest evaluations', () => {
    const run = (id: string, status: 'Completed' | 'Failed' | 'Building', finished_at: string | null) =>
      ({ id, status, duration_ms: 60_000, created_at: '2026-11-10 12:00:00', started_at: '2026-11-10 12:05:00', finished_at });
    const cardFor = (recent_evaluations: ReturnType<typeof run>[]) => {
      const task = { id: 't1', name: 'build', display_name: 'Build', description: '', active: true, recent_evaluations };
      return render(false, () => of({ items: [task], total: 1, page: 1 }), { role: null, permissions: [] }).root.querySelector('app-task-card')!;
    };

    beforeEach(() => vi.useFakeTimers({ now: new Date('2026-11-10T12:30:00Z'), toFake: ['Date'] }));
    afterEach(() => vi.useRealTimers());

    it('tells a guest when the latest evaluation finished', () => {
      const card = cardFor([run('e1', 'Failed', '2026-11-10 12:10:00'), run('e2', 'Completed', '2026-11-10 12:18:00')]);
      expect(card.querySelector('.task-card__latest-evaluation')?.textContent?.trim()).toBe('Finished 12m ago');
    });

    it('tells how long the latest evaluation runs', () => {
      const card = cardFor([run('e1', 'Building', null)]);
      expect(card.querySelector('.task-card__latest-evaluation')?.textContent?.trim()).toBe('Running for 25m 00s');
    });
  });
});

describe('ProjectDetailComponent header', () => {
  it('stars the project from its header', () => {
    const { root, starred } = render(true);
    expect(starred).toHaveBeenCalledWith({ kind: 'project', project: 'acme' });
    expect(root.querySelector('gr-star-button button')!.getAttribute('aria-pressed')).toBe('true');
    expect(root.querySelector('gr-star-button button')!.textContent!.trim()).toBe('Starred');
  });

  it('names the project by its display name on the star button', () => {
    const { fixture } = render(true);
    const star = fixture.debugElement.query(By.directive(StarButtonComponent)).componentInstance as StarButtonComponent;
    expect(star.starredItemDisplayName()).toBe('Acme');
  });

  it('shows no star to a guest', () => {
    expect(render(false).root.querySelector('gr-star-button')).toBeNull();
  });

  it('offers the project slug the CLI uses for copying, also to guests', () => {
    const copy = render(false).root.querySelector('gr-copy-field[slot="meta"]');
    expect(copy?.querySelector('code')?.textContent).toBe('acme');
    expect(copy?.querySelector('button')?.getAttribute('aria-label')).toBe('Copy project name for CLI');
  });

  it('shows Settings only to roles that can change project settings', () => {
    const headerHrefs = (root: HTMLElement) => Array.from(root.querySelectorAll('[slot="actions"] a[grButton]'), (link) => link.getAttribute('href'));
    expect(headerHrefs(render(true, undefined, { role: 'Admin', permissions: EVERY_PERMISSION }).root)).toContain('/project/acme/settings');
    TestBed.resetTestingModule();
    expect(headerHrefs(render(true, undefined, { role: 'View', permissions: ['viewProject'] }).root)).not.toContain('/project/acme/settings');
    TestBed.resetTestingModule();
    expect(headerHrefs(render(true, undefined, { role: null, permissions: [] }).root)).not.toContain('/project/acme/settings');
  });

  it('a user with only editProducts sees the Settings button and lands on SBOM', () => {
    const { root } = render(true, undefined, { role: 'Release manager', permissions: ['viewProject', 'editProducts'] });
    const settings = Array.from(root.querySelectorAll('[slot="actions"] a[grButton]')).find((link) => link.textContent?.includes('Settings'));
    expect(settings?.getAttribute('href')).toBe('/project/acme/sbom');
  });

  it('gives a viewer neither Settings nor Connect repository', () => {
    const { root } = render(true, undefined, { role: 'View', permissions: ['viewProject'] });
    const labels = Array.from(root.querySelectorAll('[slot="actions"] [grButton]')).map((el) => el.querySelector('.gr-button__label')?.textContent?.trim());
    expect(labels).not.toContain('Settings');
    expect(labels).not.toContain('Connect repository');
    expect(root.textContent).toContain('Ask a project administrator to connect a repository.');
    expect(root.textContent?.match(/No tasks yet/g)).toHaveLength(1);
  });

  it('refreshes the header with the tasks on the reload interval', () => {
    vi.useFakeTimers();
    try {
      const { root, fixture } = render(true);
      const projects = TestBed.inject(ProjectsService) as unknown as { getProject: (name: string) => Observable<unknown> };
      const getProject = vi.spyOn(projects, 'getProject').mockReturnValue(
        of({ name: 'acme', display_name: 'Acme Renamed', description: '', role: 'Admin', permissions: EVERY_PERMISSION }),
      );
      vi.advanceTimersByTime(15_000);
      fixture.detectChanges();
      expect(getProject).toHaveBeenCalledWith('acme');
      expect(root.textContent).toContain('Acme Renamed');
    } finally {
      vi.useRealTimers();
    }
  });

  it('offers no Connect repository on a project from the server configuration', () => {
    const { root } = render(true, undefined, { role: 'Admin', permissions: EVERY_PERMISSION, managed: true });
    expect(root.textContent).not.toContain('Connect repository');
  });

  it('offers neither Settings nor Connect repository to a visitor without a role', () => {
    const { root } = render(true, undefined, { role: null, permissions: [] });
    const labels = Array.from(root.querySelectorAll('[slot="actions"] [grButton]')).map((el) => el.querySelector('.gr-button__label')?.textContent?.trim());
    expect(labels).not.toContain('Settings');
    expect(labels).not.toContain('Connect repository');
  });
});

describe('ProjectDetailComponent tasks', () => {
  it('shows the empty state when the project has no tasks', () => {
    expect(render(true).root.textContent).toContain('No tasks yet');
  });

  it('shows a failed task load as an error, never as an empty project', () => {
    const { root } = render(true, () => throwError(() => new Error('database is down')));
    expect(root.textContent).toContain('Failed to load tasks');
    expect(root.textContent).toContain('database is down');
    expect(root.textContent).not.toContain('No tasks yet');
  });

  it('loads the tasks again on Try Again', () => {
    const { root, tasks, fixture } = render(true, () => throwError(() => new Error('down')));
    tasks.mockImplementation(() => of(NO_TASKS));
    root.querySelector<HTMLButtonElement>('.gr-load-state__error button')!.click();
    fixture.detectChanges();
    expect(tasks).toHaveBeenCalledTimes(2);
    expect(root.textContent).toContain('No tasks yet');
  });
});

describe('ProjectDetailComponent connect repository', () => {
  it('asks writers of a project without tasks for the repository URL in place', async () => {
    const { root, fixture } = render(true);
    await fixture.whenStable();
    fixture.detectChanges();
    expect(root.querySelector('gr-empty-state app-add-repository #add-repository-url')).not.toBeNull();
    expect(root.querySelector('[data-testid="add-repository-more-options"]')?.getAttribute('href')).toBe('/project/acme/connect?repository=');
  });

  it.each<{ viewer: string; access: Partial<ProjectResponse>; hrefs: string[] }>([
    { viewer: 'an admin', access: { role: 'Admin', permissions: EVERY_PERMISSION }, hrefs: ['/project/acme/connect'] },
    { viewer: 'a view-only member', access: { role: 'View', permissions: ['viewProject'] }, hrefs: [] },
    { viewer: 'an admin of a managed project', access: { role: 'Admin', permissions: EVERY_PERMISSION, managed: true }, hrefs: [] },
  ])('shows $viewer the Create task links $hrefs once the project has tasks', async ({ access, hrefs }) => {
    const task = { id: 'web', name: 'web', display_name: 'Web', description: '', active: true, recent_evaluations: [] };
    const { root, fixture } = render(true, () => of({ items: [task], total: 1, page: 1 }), access);
    await fixture.whenStable();
    fixture.detectChanges();
    const createTaskLinks = Array.from(root.querySelectorAll('[slot="actions"] a')).filter((a) => a.textContent?.includes('Create task'));
    expect(createTaskLinks.map((a) => a.getAttribute('href'))).toEqual(hrefs);
    expect(root.querySelector('app-add-repository')).toBeNull();
  });

  it.each([[true, ['/project/acme/releases']], [false, []]])('with products (%s) links to the releases %j, also for a stranger', (has_products, hrefs) => {
    const { root } = render(false, undefined, { role: null, permissions: [], has_products });
    const releases = [...root.querySelectorAll('[slot="actions"] a')].filter((link) => link.textContent?.includes('Releases'));
    expect(releases.map((link) => link.getAttribute('href'))).toEqual(hrefs);
  });

  it('tells view-only members whom to ask instead of offering the flow', async () => {
    const { root, fixture } = render(true, undefined, { role: 'View', permissions: ['viewProject'] });
    await fixture.whenStable();
    fixture.detectChanges();
    expect(root.textContent).not.toContain('Connect repository');
    expect(root.querySelector('app-add-repository')).toBeNull();
    expect(root.textContent).toContain('Ask a project administrator');
  });
});
