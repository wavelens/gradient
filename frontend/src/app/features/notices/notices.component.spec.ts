/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { Observable, of } from 'rxjs';
import type { NoticeResponse, NoticeScopeRef } from '@core/models';
import { ConfirmRequest, ConfirmService } from '@shared/confirm';
import { NoticeService } from '@core/services/notice.service';
import { NotifyService } from '@core/services/notify.service';
import { ProjectsService } from '@core/services/projects.service';
import { CachesService } from '@core/services/caches.service';
import { EVERY_CACHE_PERMISSION, EVERY_PERMISSION } from '@core/resolvers/access-route.testing';
import { ScopeNoticesComponent } from './notices.component';

const hour = 3_600_000;
const iso = (offset: number) => new Date(Date.now() + offset).toISOString().slice(0, 19);

const notice = (fields: Partial<NoticeResponse>): NoticeResponse => ({
  id: 'n1',
  scope: 'project',
  level: 'info',
  title: 'Shown',
  message: '',
  show_from: iso(-hour),
  show_until: null,
  created_by: 'alice',
  created_at: iso(-hour),
  updated_at: iso(-hour),
  ...fields,
});

function setup(data: Record<string, unknown>, params: Record<string, string>, notices: NoticeResponse[] = [notice({})], permissions = EVERY_PERMISSION) {
  const service = {
    list: vi.fn(() => of(notices)),
    create: vi.fn(() => of(notices[0])),
    update: vi.fn(() => of(notices[0])),
    delete: vi.fn(() => of({})),
  };
  const confirm = vi.fn((request: ConfirmRequest): Observable<unknown> => request.action());
  TestBed.configureTestingModule({
    imports: [ScopeNoticesComponent],
    providers: [
      provideRouter([]),
      { provide: NoticeService, useValue: service },
      { provide: NotifyService, useValue: { success: vi.fn(), failure: vi.fn() } },
      { provide: ConfirmService, useValue: { confirm } },
      { provide: ProjectsService, useValue: { getProject: () => of({ display_name: 'Acme' }) } },
      { provide: CachesService, useValue: { getCache: () => of({ display_name: 'Main' }), getSubscriptionRequests: () => of([]) } },
      {
        provide: ActivatedRoute,
        useFactory: () => {
          const routeData = { projectAccess: { project: { permissions, role: 'Admin' } }, ...data };
          const parentData = { cacheAccess: { cache: { permissions: EVERY_CACHE_PERMISSION } } };
          return {
            snapshot: { data: routeData, paramMap: convertToParamMap(params) },
            data: of(routeData),
            parent: { snapshot: { data: parentData, paramMap: convertToParamMap(params) }, data: of(parentData) },
          };
        },
      },
    ],
  });
  const fixture = TestBed.createComponent(ScopeNoticesComponent);
  fixture.detectChanges();
  const root = fixture.nativeElement as HTMLElement;
  return { fixture, component: fixture.componentInstance, service, confirm, root };
}

describe('ScopeNoticesComponent', () => {
  it('lists shown notices before scheduled and ended ones, with their window and author', () => {
    const { root } = setup({ noticeScope: 'project' }, { project: 'p' }, [
      notice({ id: 'ended', title: 'Ended', show_from: iso(-3 * hour), show_until: iso(-2 * hour) }),
      notice({ id: 'later', title: 'Later', show_from: iso(2 * hour) }),
      notice({ id: 'now', title: 'Now', level: 'urgent' }),
    ]);
    const titles = Array.from(root.querySelectorAll('.notice-title')).map((title) => title.textContent);
    expect(titles).toEqual(['Now', 'Later', 'Ended']);
    expect(root.textContent).toContain('Scheduled');
    expect(root.textContent).toContain('· until deleted · by alice');
  });

  it.each<{ scope: string; params: Record<string, string>; path: NoticeScopeRef }>([
    { scope: 'project', params: { project: 'p' }, path: { kind: 'project', name: 'p' } },
    { scope: 'cache', params: { cache: 'c' }, path: { kind: 'cache', name: 'c' } },
    { scope: 'server', params: {}, path: { kind: 'server' } },
  ])('loads the notices of the $scope scope', ({ scope, params, path }) => {
    const { service } = setup({ noticeScope: scope }, params);
    expect(service.list).toHaveBeenCalledWith(path);
  });

  it('refuses the page to project members without the notices permission', () => {
    const { service, root } = setup({ noticeScope: 'project' }, { project: 'p' }, [], ['viewProject']);
    expect(service.list).not.toHaveBeenCalled();
    expect(root.textContent).toContain('Only the admins of this project can view this.');
  });

  it('creates a notice with a trimmed title and no end, starting right away', () => {
    const { component, service } = setup({ noticeScope: 'project' }, { project: 'p' });
    component.openForm(null);
    component.level.set('warning');
    component.title.set('  Maintenance  ');
    component.save();
    expect(service.create).toHaveBeenCalledWith({ kind: 'project', name: 'p' }, { level: 'warning', title: 'Maintenance', message: '', show_until: null });
  });

  it('requires a title and an end after the start', () => {
    const { component, service } = setup({ noticeScope: 'project' }, { project: 'p' });
    component.openForm(null);
    component.showFrom.set('2030-01-02T10:00');
    component.showUntil.set('2030-01-02T09:00');
    component.save();
    expect(component.titleError()).toBe('Enter a title.');
    expect(component.showUntilError()).toBe('Choose an end after the start.');
    expect(service.create).not.toHaveBeenCalled();
  });

  it('clears the end of an edited notice', () => {
    const edited = notice({ show_until: iso(hour) });
    const { component, service } = setup({ noticeScope: 'project' }, { project: 'p' }, [edited]);
    component.openForm(edited);
    component.showUntil.set('');
    component.save();
    expect(service.update).toHaveBeenCalledWith({ kind: 'project', name: 'p' }, 'n1', expect.objectContaining({ show_until: null }));
  });

  it('publishes a scheduled notice right away when its start is cleared', () => {
    const scheduled = notice({ show_from: iso(2 * hour) });
    const { component, service } = setup({ noticeScope: 'project' }, { project: 'p' }, [scheduled]);
    component.openForm(scheduled);
    component.showFrom.set('');
    component.save();
    const body = (service.update.mock.calls[0] as unknown[])[2] as { show_from: string };
    expect(Math.abs(Date.parse(body.show_from + 'Z') - Date.now())).toBeLessThan(60_000);
  });

  it('deletes a notice after confirmation', () => {
    const { component, service, confirm } = setup({ noticeScope: 'project' }, { project: 'p' });
    component.delete(notice({}));
    expect(confirm).toHaveBeenCalled();
    expect(service.delete).toHaveBeenCalledWith({ kind: 'project', name: 'p' }, 'n1');
  });
});
