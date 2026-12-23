/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, Router, convertToParamMap, provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { BehaviorSubject, EMPTY, NEVER, Observable, Subject, of, throwError } from 'rxjs';
import { ConfirmRequest, ConfirmService } from '@shared/confirm';
import { CacheNarsComponent } from './cache-nars.component';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { CachesService } from '@core/services/caches.service';
import { NarSummary, NarStats, Paginated } from '@core/models';

const NAR = {
  hash: 'abc123',
  store_path: '/nix/store/abc123-hello',
  package: 'hello',
  nar_size: 1024,
  file_size: 512,
  created_at: '2026-10-05T10:00:00',
  last_fetched_at: null,
  signed: true,
};
const PAGE: Paginated<NarSummary[]> = { items: [NAR], total: 1, page: 1, per_page: 50 };

function render(
  nars: () => Observable<Paginated<NarSummary[]>>,
  stats: () => Observable<NarStats> = () => NEVER,
  confirm: (request: ConfirmRequest) => Observable<unknown> = (request) => request.action(),
) {
  const query = new BehaviorSubject(convertToParamMap({}));
  const getCache = vi.fn(() => NEVER);
  TestBed.configureTestingModule({
    imports: [CacheNarsComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      {
        provide: CachesService,
        useValue: { getCache, getCacheNars: vi.fn(nars), getCacheNarStats: stats },
      },
      {
        provide: ActivatedRoute,
        useValue: {
          snapshot: { paramMap: convertToParamMap({ cache: 'main' }) },
          queryParamMap: query,
          parent: { data: of({}) },
        },
      },
      { provide: ConfirmService, useValue: { confirm } },
    ],
  });
  TestBed.inject(BreadcrumbsService).rememberCache('main', 'Main');
  const fixture = TestBed.createComponent(CacheNarsComponent);
  fixture.detectChanges();
  return { fixture, query, getCache, root: fixture.nativeElement as HTMLElement };
}

describe('CacheNarsComponent loading', () => {
  it('names the cache in the breadcrumb at once from the name the resolver remembered', () => {
    const { root, getCache } = render(() => NEVER);
    const crumbs = Array.from(root.querySelectorAll('.breadcrumb-link, .breadcrumb-current'));
    expect(crumbs.map((crumb) => crumb.textContent?.trim())).toEqual(['Caches', 'Main', 'Packages']);
    expect(getCache).not.toHaveBeenCalled();
  });

  it('lays out the stat cards and the table with placeholders until the data arrives', () => {
    const { root } = render(() => NEVER);
    expect(root.querySelector('gr-loading-spinner')).toBeNull();
    expect(root.querySelectorAll('.stat-value gr-skeleton').length).toBe(4);
    const table = root.querySelector('gr-table')!;
    expect(table.getAttribute('aria-busy')).toBe('true');
    expect(table.querySelectorAll('th').length).toBeGreaterThan(0);
    expect(table.querySelector('tbody gr-skeleton')).not.toBeNull();
    expect(root.querySelector('.pagination')).toBeNull();
  });

  it('keeps the current rows while the next page loads', () => {
    let calls = 0;
    const { fixture, query, root } = render(() => (++calls === 1 ? of(PAGE) : NEVER));
    query.next(convertToParamMap({ page: '2' }));
    fixture.detectChanges();
    expect(root.querySelector('tbody')?.textContent).toContain('abc123');
    expect(root.querySelector('tbody gr-skeleton')).toBeNull();
    expect(root.querySelector('gr-table')?.getAttribute('aria-busy')).toBe('true');
  });

  it('ignores the late answer of an older filter and loads the statistics once', () => {
    const slow = new Subject<typeof PAGE>();
    let calls = 0;
    const stats = vi.fn(() => NEVER);
    const { fixture, query } = render(() => (++calls === 2 ? slow : of(PAGE)), stats);
    query.next(convertToParamMap({ package: 'hello' }));
    query.next(convertToParamMap({}));
    slow.next({ ...PAGE, items: [], total: 0 });
    expect(fixture.componentInstance.rows()).toEqual([NAR]);
    expect(stats).toHaveBeenCalledTimes(1);
  });

  it('replaces stale rows with the error when a reload fails, and loads again on Try Again', () => {
    let calls = 0;
    const { fixture, query, root } = render(() => (++calls === 2 ? throwError(() => ({ status: 500, message: 'database is down' })) : of(PAGE)));
    query.next(convertToParamMap({ page: '2' }));
    fixture.detectChanges();
    expect(root.textContent).toContain('Failed to load packages');
    expect(root.textContent).toContain('database is down');
    expect(root.querySelector('tbody')).toBeNull();
    expect(root.textContent).not.toContain('No packages found');
    root.querySelector<HTMLButtonElement>('.gr-load-state__error button')?.click();
    fixture.detectChanges();
    expect(root.querySelector('tbody')?.textContent).toContain('abc123');
  });

  it('mentions filters in the empty state only when a search filter is set', () => {
    const empty = { ...PAGE, items: [], total: 0 };
    const { fixture, query, root } = render(() => of(empty));
    expect(root.textContent).toContain('No packages found');
    expect(root.textContent).not.toContain('current filters');
    query.next(convertToParamMap({ package: 'hello' }));
    fixture.detectChanges();
    expect(root.textContent).toContain('No archives match the current filters.');
  });

  it('says in one line that an empty cache has no packages yet', () => {
    const stats = { total_nars: 0, total_nar_size: 0, total_file_size: 0, last_uploaded_at: null, oldest_fetched_at: null } as NarStats;
    const { root } = render(() => of({ ...PAGE, items: [], total: 0 }), () => of(stats));
    expect(root.querySelector('[data-testid="no-packages"] a')?.getAttribute('href')).toBe('/caches/main');
    expect(root.querySelector('gr-stat-card')).toBeNull();
    expect(root.querySelector('form[role="search"]')).toBeNull();
    expect(root.querySelector('gr-table')).toBeNull();
  });

  it('lists the package first and shows the pager only with more than one page', () => {
    const { fixture, root } = render(() => of(PAGE));
    expect(Array.from(root.querySelectorAll('th')).slice(0, 2).map((th) => th.textContent?.trim())).toEqual(['Package', 'Hash']);
    expect(root.querySelector('.pagination')).toBeNull();
    fixture.componentInstance.total.set(120);
    fixture.detectChanges();
    expect(root.querySelector('.pagination')?.textContent).toContain('Page 1 of 3');
  });

  it('shows a stats failure with Retry in place of the stat cards', () => {
    const stats = vi.fn()
      .mockReturnValueOnce(throwError(() => ({ status: 500 })))
      .mockReturnValue(of({ total_nars: 3, total_nar_size: 10, total_file_size: 5, last_uploaded_at: null }));
    const { fixture, root } = render(() => of(PAGE), stats);
    expect(root.querySelector('gr-stat-card')).toBeNull();
    expect(root.textContent).toContain('Failed to load cache statistics');
    (root.querySelector('.gr-load-state__error button') as HTMLButtonElement).click();
    fixture.detectChanges();
    expect(root.querySelectorAll('gr-stat-card')).toHaveLength(4);
  });
});

describe('CacheNarsComponent delete', () => {
  it('asks before deleting, naming the NAR hash, then drops the row', () => {
    const confirm = vi.fn((request: ConfirmRequest) => request.action());
    const { fixture } = render(() => of(PAGE), undefined, confirm);
    const service = TestBed.inject(CachesService) as unknown as { deleteCacheNar: () => unknown };
    service.deleteCacheNar = vi.fn(() => of('ok'));
    fixture.componentInstance.askDelete(NAR);
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ title: 'Delete package', target: 'hello (abc123)' }));
    expect(service.deleteCacheNar).toHaveBeenCalledWith('main', 'abc123');
    expect(fixture.componentInstance.rows()).toEqual([]);
  });

  it('sends nothing when the deletion is cancelled', () => {
    const { fixture } = render(() => of(PAGE), undefined, vi.fn(() => EMPTY));
    const service = TestBed.inject(CachesService) as unknown as { deleteCacheNar: () => unknown };
    service.deleteCacheNar = vi.fn(() => of('ok'));
    fixture.componentInstance.askDelete(NAR);
    expect(service.deleteCacheNar).not.toHaveBeenCalled();
    expect(fixture.componentInstance.rows()).toEqual([NAR]);
  });
});

describe('CacheNarsComponent signing', () => {
  it('marks only the unsigned rows', () => {
    const items = [NAR, { ...NAR, hash: 'def456', signed: false }];
    const { root } = render(() => of({ ...PAGE, items, total: 2 }));
    expect(root.querySelectorAll('[data-testid="unsigned-badge"]')).toHaveLength(1);
  });
});

describe('CacheNarsComponent pinning', () => {
  it('show pin badge with pinned username on pinned rows only', () => {
    const items = [NAR, { ...NAR, hash: 'def456', pinned_at: '2026-10-06T10:00:00', pinned_by_username: 'alice' }];
    const { root } = render(() => of({ ...PAGE, items, total: 2 }));
    const badges = root.querySelectorAll('[data-testid="pinned-badge"]');
    expect(badges).toHaveLength(1);
    expect(badges[0].textContent).toContain('alice');
  });

  it('keep the action column as a table cell so the pin button can align with the header', () => {
    const { root } = render(() => of(PAGE));
    const cells = Array.from(root.querySelectorAll<HTMLElement>('tbody tr:first-child > td'));
    expect(cells).toHaveLength(root.querySelectorAll('thead th').length);
    expect(cells.map((cell) => getComputedStyle(cell).display)).not.toContain('flex');
  });

  it('request only pinned packages with pinned=true in URL', () => {
    const { fixture, query } = render(() => of(PAGE));
    query.next(convertToParamMap({ pinned: 'true' }));
    fixture.detectChanges();
    expect(TestBed.inject(CachesService).getCacheNars).toHaveBeenLastCalledWith('main', expect.objectContaining({ pinned: true }));
  });
});

describe('CacheNarsComponent hash link', () => {
  it('open details for the store path from the hash link once and keep the filter', () => {
    const { fixture, query } = render(() => of(PAGE));
    const service = TestBed.inject(CachesService) as unknown as { getCacheNar: () => unknown };
    service.getCacheNar = vi.fn(() => NEVER);
    query.next(convertToParamMap({ hash: 'abc123' }));
    fixture.detectChanges();
    expect(fixture.componentInstance.selected()).toEqual(NAR);
    expect(fixture.componentInstance.search()).toBe('abc123');
    expect(service.getCacheNar).toHaveBeenCalledWith('main', 'abc123');

    fixture.componentInstance.closeDrawer();
    query.next(convertToParamMap({ hash: 'abc123', sort: 'nar_size' }));
    fixture.detectChanges();
    expect(fixture.componentInstance.selected()).toBeNull();
  });

  it('usual empty state and no details drawer for hash link with no store path', () => {
    const { fixture, query, root } = render(() => of({ ...PAGE, items: [], total: 0 }));
    query.next(convertToParamMap({ hash: 'abc123' }));
    fixture.detectChanges();
    expect(fixture.componentInstance.selected()).toBeNull();
    expect(root.textContent).toContain('No archives match the current filters.');
  });
});

describe('CacheNarsComponent paging', () => {
  it('moves to the last page that has rows when the requested page is past the end', () => {
    const { fixture, query } = render(() => of({ ...PAGE, items: [], total: 60, page: 3 }));
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigate').mockResolvedValue(true);
    query.next(convertToParamMap({ page: '3' }));
    fixture.detectChanges();
    expect(navigate).toHaveBeenCalledWith([], expect.objectContaining({ queryParams: { page: 2 } }));
  });

  it('Delete last row on page -> previous page', () => {
    const { fixture, query } = render(() => of({ ...PAGE, total: 51, page: 2 }));
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigate').mockResolvedValue(true);
    query.next(convertToParamMap({ page: '2' }));
    const service = TestBed.inject(CachesService) as unknown as { deleteCacheNar: () => unknown };
    service.deleteCacheNar = vi.fn(() => of('ok'));
    fixture.componentInstance.askDelete(NAR);
    expect(navigate).toHaveBeenCalledWith([], expect.objectContaining({ queryParams: { page: 1 } }));
  });
});

describe('CacheNarsComponent sorting', () => {
  it.each([
    { label: 'Package', sort: 'package', order: 'asc' },
    { label: 'Uncompressed size', sort: 'nar_size', order: 'desc' },
    { label: 'Compressed size', sort: 'file_size', order: 'desc' },
    { label: 'Created', sort: 'created_at', order: 'asc' },
    { label: 'Last fetched', sort: 'last_fetched_at', order: 'desc' },
    { label: 'Pinned', sort: 'pinned_at', order: 'desc' },
  ])('sorts rows by $label header in $order order', ({ label, sort, order }) => {
    const { root } = render(() => of(PAGE));
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigate').mockResolvedValue(true);
    const header = Array.from(root.querySelectorAll<HTMLButtonElement>('th .gr-th-sort')).find(
      (button) => button.textContent?.trim().startsWith(label),
    )!;
    header.click();
    expect(navigate).toHaveBeenCalledWith([], expect.objectContaining({ queryParams: expect.objectContaining({ sort, order }) }));
  });

  it('does not show a sort button in the hash column header of the cached NAR packages table', () => {
    const { root } = render(() => of(PAGE));
    const labels = Array.from(root.querySelectorAll('th .gr-th-sort')).map((button) => button.textContent?.trim());
    expect(labels).not.toContain('Hash');
  });
});
