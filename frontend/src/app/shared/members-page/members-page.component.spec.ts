/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { Observable, of, throwError } from 'rxjs';
import type { AccessState, KeyOrWorkerWithAccessToProjectOrCache, PersonWithAccessToProjectOrCache, TeamGrantEntry, TeamMemberItem, TeamResponse } from '@core/models';
import { AuthService } from '@core/services/auth.service';
import { CachesService } from '@core/services/caches.service';
import { NotifyService } from '@core/services/notify.service';
import { ProjectsService } from '@core/services/projects.service';
import { TeamsService } from '@core/services/teams.service';
import { UserService } from '@core/services/user.service';
import { WorkersService } from '@core/services/workers.service';
import { cacheAccessData, projectRouteStub } from '@core/resolvers/access-route.testing';
import { ConfirmRequest, ConfirmService } from '@shared/confirm';
import type { MembersPageTab } from '@shared/routing';
import { MembersPageComponent } from './members-page.component';

const admin: AccessState = { managed: false, canEdit: true, canTrigger: true };
const viewer: AccessState = { managed: false, canEdit: false, canTrigger: false };
const aliceTeam = { name: 'alice-team', display_name: 'Alice Team' };

const people: PersonWithAccessToProjectOrCache[] = [
  { user: 'alice', user_display_name: 'Alice', role: 'Admin', permissions: [], reasons: [{ kind: 'direct', role: 'Admin', applies: true, managed: false }] },
  {
    user: 'carol',
    user_display_name: 'Carol',
    role: 'Write',
    permissions: [],
    reasons: [
      { kind: 'direct', role: 'Write', applies: true, managed: false },
      { kind: 'team', team: aliceTeam, role: 'View', applies: false, managed: false },
    ],
  },
  { user: 'dave', user_display_name: 'Dave', role: 'View', permissions: [], reasons: [{ kind: 'owner', team: aliceTeam, role: 'View', applies: true, managed: false }] },
  { user: 'root', user_display_name: 'Root', role: null, permissions: [], reasons: [{ kind: 'superuser', applies: true, managed: false }] },
];

const builtInRoles = {
  roles: ['Admin', 'Write', 'View'].map((name) => ({ id: name, name, builtin: true, permissions: [], project: null })),
  available_permissions: [],
};

const keysAndWorkers: KeyOrWorkerWithAccessToProjectOrCache[] = [
  { kind: 'api_key', id: 'k1', name: 'deploy', created_by: 'carol', created_at: '2026-01-01T00:00:00', managed: false },
  { kind: 'ssh_key', id: 's1', name: 'laptop', created_by: 'carol', created_at: '2026-01-01T00:00:00', managed: false },
  { kind: 'ssh_key', id: 's2', name: 'from-state', created_by: 'carol', created_at: '2026-01-01T00:00:00', managed: true },
  { kind: 'worker', id: 'w1', name: 'builder-1', created_by: 'carol', created_at: '2026-01-01T00:00:00', managed: false },
  { kind: 'api_key', id: 'k2', name: 'other-creator', created_by: 'dave', created_at: '2026-01-01T00:00:00', managed: false },
  { kind: 'api_key', id: 'k3', name: 'unknown-creator', created_by: null, created_at: '2026-01-01T00:00:00', managed: false },
  { kind: 'team_worker', id: 'w2', name: 'team-builder', created_by: 'carol', created_at: '2026-01-01T00:00:00', managed: false },
];

function memberService() {
  const deleteApiKey = vi.fn(() => of('ok'));
  const deleteSshKey = vi.fn((): Observable<string> => of('ok'));
  return {
    deleteApiKey,
    deleteSshKey,
    getApiKeyRequests: () => ({ delete: deleteApiKey }),
    getApiKeyRequestsClient: () => ({ delete: deleteApiKey }),
    getSshKeyRequests: () => ({ delete: deleteSshKey }),
    keysAndWorkers: vi.fn((): Observable<KeyOrWorkerWithAccessToProjectOrCache[]> => of(keysAndWorkers)),
    removeOwnMembership: vi.fn(() => of('ok')),
    getAccess: vi.fn(() => of(people)),
    getInvitations: vi.fn(() => of([])),
    getRoles: vi.fn(() => of(builtInRoles)),
    addMember: vi.fn(() => of('ok')),
    updateMemberRole: vi.fn(() => of('ok')),
    updateMember: vi.fn(() => of('ok')),
    removeMember: vi.fn(() => of('ok')),
    getProject: vi.fn(() => of({})),
    getCache: vi.fn(() => of({})),
  };
}

function setup(route: Partial<ActivatedRoute>, options: { superuser?: boolean; teamMembers?: TeamMemberItem[]; projectGrants?: TeamGrantEntry[] } = {}) {
  const projects = memberService();
  const caches = memberService();
  const teams = {
    members: vi.fn(() => of(options.teamMembers ?? [])),
    invitations: vi.fn(() => of([])),
    projectGrants: () => of(options.projectGrants ?? []),
    list: () => of([]),
    cacheGrants: () => of([]),
    get: () => of({}),
    removeMember: vi.fn(() => of('ok')),
    removeOwnMembership: vi.fn(() => of('ok')),
  };
  const workers = { deleteWorker: vi.fn(() => of('ok')) };
  const notify = { success: vi.fn(), failure: vi.fn() };
  const confirm = vi.fn((request: ConfirmRequest): Observable<unknown> => request.action());
  TestBed.configureTestingModule({
    imports: [MembersPageComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      { provide: ActivatedRoute, useValue: route },
      { provide: AuthService, useValue: { user: signal({ username: 'alice', superuser: options.superuser ?? false }), isAuthenticated: () => true } },
      { provide: ProjectsService, useValue: projects },
      { provide: CachesService, useValue: caches },
      { provide: TeamsService, useValue: teams },
      { provide: WorkersService, useValue: workers },
      { provide: UserService, useValue: { searchUsers: () => of([]) } },
      { provide: NotifyService, useValue: notify },
      { provide: ConfirmService, useValue: { confirm } },
    ],
  });
  const fixture = TestBed.createComponent(MembersPageComponent);
  fixture.detectChanges();
  return { fixture, root: fixture.nativeElement as HTMLElement, projects, caches, teams, workers, notify, confirm };
}

function projectRoute(access: AccessState, tab: MembersPageTab = 'people', role?: string | null): Partial<ActivatedRoute> {
  const route = projectRouteStub('acme', access, role === undefined ? {} : { role, permissions: [] });
  (route.snapshot as unknown as { data: Record<string, unknown> }).data['membersPageTab'] = tab;
  return route;
}

function cacheRoute(access: AccessState, role: string | null): Partial<ActivatedRoute> {
  return {
    snapshot: { paramMap: convertToParamMap({ cache: 'main' }), data: { membersPageTab: 'people' } } as never,
    data: of({}),
    parent: { data: of(cacheAccessData(access, { name: 'main', role })) } as never,
  };
}

function teamRoute(role: TeamResponse['role']): Partial<ActivatedRoute> {
  const data = { teamAccess: { team: { name: 'platform', display_name: 'Platform', managed: false, role } }, membersPageTab: 'people' };
  return { snapshot: { paramMap: convertToParamMap({ team: 'platform' }), data } as never, data: of(data) };
}

function rowButtonLabels(root: HTMLElement, user: string): string[] {
  const row = Array.from(root.querySelectorAll('gr-row')).find((entry) => entry.querySelector('.entity-name__slug')?.textContent?.trim() === user);
  return Array.from(row?.querySelectorAll('button[grButton]') ?? [], (button) => button.querySelector('.gr-button__label')?.textContent?.trim() ?? '');
}

function tabLabels(root: HTMLElement): string[] {
  return Array.from(root.querySelectorAll('.link-tab'), (tab) => tab.textContent?.trim() ?? '');
}

function rowMeta(root: HTMLElement, user: string): string {
  const row = Array.from(root.querySelectorAll('gr-row')).find((entry) => entry.querySelector('.entity-name__slug')?.textContent?.trim() === user);
  return row?.querySelector('[slot="meta"]')?.textContent?.replace(/\s+/g, ' ').trim() ?? '';
}

describe('MembersPageComponent tabs', () => {
  it('shows Pending only to people who manage members and Roles only to members', () => {
    expect(tabLabels(setup(projectRoute(admin)).root)).toEqual(['People', 'Teams', 'Pending', 'Roles']);
    TestBed.resetTestingModule();
    expect(tabLabels(setup(projectRoute(viewer)).root)).toEqual(['People', 'Teams', 'Roles']);
    TestBed.resetTestingModule();
    expect(tabLabels(setup(projectRoute(viewer, 'people', null)).root)).toEqual(['People', 'Teams']);
  });

  it('links each tab to its own address', () => {
    const hrefs = Array.from(setup(projectRoute(admin)).root.querySelectorAll('.link-tab'), (tab) => tab.getAttribute('href'));
    expect(hrefs).toEqual(['/project/acme/members/people', '/project/acme/members/teams', '/project/acme/members/pending', '/project/acme/members/roles']);
  });

  it('blocks the Pending tab for people who cannot manage members', () => {
    const { root, projects } = setup(projectRoute(viewer, 'pending'));
    expect(root.querySelector('app-pending-invitations-and-team-grant-requests')).toBeNull();
    expect(projects.getInvitations).not.toHaveBeenCalled();
  });
});

describe('MembersPageComponent people', () => {
  it('names where the access of every person comes from', () => {
    const { root } = setup(projectRoute(admin));
    expect(rowMeta(root, 'carol')).toBe('Direct · From Alice Team (alice-team), overridden by direct role');
    expect(rowMeta(root, 'dave')).toBe('From owner team Alice Team (alice-team)');
    expect(rowMeta(root, 'root')).toBe('Instance administrator');
  });

  it('shows the display name of every person with the username beside it', () => {
    const name = setup(projectRoute(admin)).root.querySelector('gr-row gr-entity-name');
    expect(name?.querySelector('.entity-name__display')?.textContent?.trim()).toBe('Alice');
    expect(name?.querySelector('.entity-name__slug')?.textContent?.trim()).toBe('alice');
    expect(name?.getAttribute('title')).toBe('Alice (alice)');
  });

  it('shows roles as read-only badges without Invite Member to a viewer', () => {
    const { root } = setup(projectRoute(viewer));
    expect(root.querySelector('gr-row gr-select')).toBeNull();
    expect(root.querySelector('gr-row gr-badge')?.textContent?.trim()).toBe('Admin');
    expect(root.textContent).not.toContain('Invite Member');
  });

  it('changes a direct role in place', () => {
    const { fixture, projects, notify } = setup(projectRoute(admin));
    fixture.componentInstance.updateMemberRole({ user: 'carol', role: 'Admin' });
    expect(projects.updateMemberRole).toHaveBeenCalledWith('acme', 'carol', 'Admin');
    expect(projects.addMember).not.toHaveBeenCalled();
    expect(notify.success).toHaveBeenCalledWith('Member role saved');
  });

  it('adds a direct role right away for someone who has access only through a team and reloads the sources', () => {
    const { fixture, projects } = setup(projectRoute(admin));
    fixture.componentInstance.updateMemberRole({ user: 'dave', role: 'Write' });
    expect(projects.addMember).toHaveBeenCalledWith('acme', 'dave', 'Write', true);
    expect(projects.getAccess).toHaveBeenCalledTimes(2);
  });

  it('says which team access remains on removal and links to that team', () => {
    const { fixture, projects, confirm, notify } = setup(projectRoute(admin));
    fixture.componentInstance.removeMember('carol');
    const request = confirm.mock.calls[0][0];
    expect(request.consequence).toBe('Roles for carol still include View through Alice Team (alice-team).');
    expect(request.consequenceLink?.label).toBe('Open Alice Team (alice-team)');
    expect(String(request.consequenceLink?.link)).toBe('/team/alice-team');
    expect(projects.removeMember).toHaveBeenCalledWith('acme', 'carol');
    expect(notify.success).toHaveBeenCalledWith('Member deleted');
  });

  it('removes a person without team access from the list and links nowhere', () => {
    const { fixture, confirm } = setup(projectRoute(admin));
    fixture.componentInstance.removeMember('alice');
    expect(confirm.mock.calls[0][0].consequenceLink).toBeUndefined();
    expect(confirm.mock.calls[0][0].consequence).toBe('You lose all access to this project.');
    expect(fixture.componentInstance.rows().map((row) => row.user)).not.toContain('alice');
  });
});

describe('MembersPageComponent leaving', () => {
  it('offers Leave on the own row to viewers and to the only admin', () => {
    const asViewer = setup(projectRoute(viewer)).root;
    expect(rowButtonLabels(asViewer, 'alice')).toEqual(['Leave']);
    expect(rowButtonLabels(asViewer, 'carol')).toEqual([]);
    TestBed.resetTestingModule();
    const asAdmin = setup(projectRoute(admin)).root;
    expect(rowButtonLabels(asAdmin, 'alice')).toContain('Leave');
    expect(rowButtonLabels(asAdmin, 'carol')).toContain('Remove');
  });

  it.each([
    { place: 'project', route: () => projectRoute(viewer) },
    { place: 'cache', route: () => cacheRoute(viewer, 'View') },
    { place: 'team', route: () => teamRoute('member') },
  ])('ends the own membership of a $place', ({ place, route }) => {
    const { fixture, projects, caches, teams, notify, confirm } = setup(route(), {
      teamMembers: [{ user: 'alice', name: 'Alice', role: 'member', source: 'api' }],
    });
    fixture.componentInstance.removeMember('alice');
    const service = place === 'project' ? projects : place === 'cache' ? caches : teams;
    expect(confirm.mock.calls[0][0]).toMatchObject({ title: `Leave ${place}`, confirmLabel: 'Leave', checkGroups: [] });
    expect(service.removeOwnMembership).toHaveBeenCalledOnce();
    expect(service.removeMember).not.toHaveBeenCalled();
    expect(notify.success).toHaveBeenCalledWith(`You left the ${place}`);
  });
});

describe('MembersPageComponent keys and workers of a removed member', () => {
  const fullAccess = () => {
    const route = projectRouteStub('acme', admin, { permissions: ['manageMembers', 'manageProjectApiAndLoginKeys'] });
    (route.snapshot as unknown as { data: Record<string, unknown> }).data['membersPageTab'] = 'people';
    return route;
  };
  const confirmWith = (selected: string[]) => (request: ConfirmRequest) => request.action(selected);

  it('lists only what the member created and blocks what the viewer cannot delete', () => {
    const { fixture, confirm } = setup(fullAccess());
    fixture.componentInstance.removeMember('carol');
    expect(confirm.mock.calls[0][0].checkGroups).toEqual([
      { label: 'API Keys', items: [{ value: 'api_key:k1', label: 'deploy', description: undefined, disabled: false }] },
      {
        label: 'SSH Keys',
        items: [
          { value: 'ssh_key:s1', label: 'laptop', description: undefined, disabled: false },
          { value: 'ssh_key:s2', label: 'from-state', description: 'Managed by the server configuration', disabled: true },
        ],
      },
      { label: 'Workers', items: [{ value: 'worker:w1', label: 'builder-1', description: "Your role can't delete this", disabled: true }] },
    ]);
  });

  it('deletes only the selected items after the removal', () => {
    const { fixture, projects, workers, confirm } = setup(fullAccess());
    confirm.mockImplementation(confirmWith(['api_key:k1', 'worker:w1']));
    fixture.componentInstance.removeMember('carol');
    expect(projects.removeMember).toHaveBeenCalledWith('acme', 'carol');
    expect(projects.deleteApiKey).toHaveBeenCalledExactlyOnceWith(keysAndWorkers[0]);
    expect(workers.deleteWorker).toHaveBeenCalledExactlyOnceWith('acme', 'w1');
    expect(projects.deleteSshKey).not.toHaveBeenCalled();
  });

  it('keeps the removal and names the items that could not be deleted', () => {
    const { fixture, projects, notify, confirm } = setup(fullAccess());
    const refused = new Error('refused');
    projects.deleteSshKey.mockReturnValue(throwError(() => refused));
    confirm.mockImplementation(confirmWith(['api_key:k1', 'ssh_key:s1']));
    fixture.componentInstance.removeMember('carol');
    expect(notify.failure).toHaveBeenCalledWith('Failed to delete: laptop', refused);
    expect(notify.success).toHaveBeenCalledWith('Member deleted');
  });

  it('still offers the removal when the keys and workers cannot be loaded', () => {
    const { fixture, projects, notify, confirm } = setup(fullAccess());
    projects.keysAndWorkers.mockReturnValue(throwError(() => new Error('offline')));
    fixture.componentInstance.removeMember('carol');
    expect(notify.failure).toHaveBeenCalledOnce();
    expect(confirm.mock.calls[0][0].checkGroups).toEqual([]);
    expect(projects.removeMember).toHaveBeenCalledWith('acme', 'carol');
  });
});

describe('MembersPageComponent teams', () => {
  it('Display Workers switch and read-only badge in Teams tab. People who manage workers get the switch. Viewers get the badge.', () => {
    const projectGrants: TeamGrantEntry[] = [{ team: 'platform', display_name: 'Platform', role: 'View', users: true, workers: false, pending: false }];
    const route = projectRouteStub('acme', viewer, { permissions: ['viewProject', 'manageWorkers'] });
    (route.snapshot as unknown as { data: Record<string, unknown> }).data['membersPageTab'] = 'teams';
    const workersManager = setup(route, { projectGrants }).root;
    expect(workersManager.querySelector('#team-grant-workers-platform')).not.toBeNull();
    TestBed.resetTestingModule();
    const readOnly = setup(projectRoute(viewer, 'teams'), { projectGrants }).root;
    expect(readOnly.querySelector('gr-checkbox')).toBeNull();
    expect(readOnly.querySelector('gr-row gr-badge')?.textContent?.trim()).toBe('No workers');
  });
});

describe('MembersPageComponent settings layout', () => {
  it.each([
    { place: 'project', route: () => projectRoute(viewer), navigation: 'app-project-settings-navigation' },
    { place: 'cache', route: () => cacheRoute(viewer, 'View'), navigation: 'app-cache-settings-navigation' },
    { place: 'team', route: () => teamRoute('member'), navigation: 'app-team-settings-navigation' },
  ])('show settings navigation and members on current page, breadcrumb trail ending with Settings ($place)', ({ route, navigation }) => {
    const { root, fixture } = setup(route());
    const labels = Array.from(root.querySelectorAll(`${navigation} .side-navigation-label`), (label) => label.textContent);
    expect(labels).toContain('Members');
    expect(fixture.componentInstance.breadcrumb().at(-1)?.label).toBe('Settings');
  });
});

describe('MembersPageComponent other places', () => {
  it('shows no access on a cache to people outside it without asking the server', () => {
    const { root, caches } = setup(cacheRoute(viewer, null));
    expect(caches.getAccess).not.toHaveBeenCalled();
    expect(root.textContent).toContain('Only the members of this cache can view this.');
  });

  it('lists the people of a cache to its members', () => {
    const { root, caches } = setup(cacheRoute(viewer, 'View'));
    expect(caches.getAccess).toHaveBeenCalledWith('main');
    expect(rowMeta(root, 'dave')).toBe('From owner team Alice Team (alice-team)');
  });

  it('lists team members with their source and offers People and Pending to team admins', () => {
    const { root, teams } = setup(teamRoute('admin'), {
      teamMembers: [
        { user: 'alice', name: 'Alice', role: 'admin', source: 'api' },
        { user: 'erin', name: 'Erin', role: 'member', source: 'group' },
      ],
    });
    expect(teams.members).toHaveBeenCalledWith('platform');
    expect(tabLabels(root)).toEqual(['People', 'Pending']);
    expect(rowMeta(root, 'erin')).toBe('From a group in the identity provider');
  });
});
