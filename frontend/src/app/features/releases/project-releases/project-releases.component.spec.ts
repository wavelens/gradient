/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { Observable, of, throwError } from 'rxjs';
import type { Permission, ProjectProduct, ReleaseSummary } from '@core/models';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { buildReleaseSummary } from '@shared/releases/release.testing';
import { releaseSbomPageTestActions } from '../release-sbom-page/release-sbom-page-actions.testing';
import { ProjectReleasesComponent } from './project-releases.component';

const { clean } = releaseSbomPageTestActions;
const toFix = (open_questions: number): ReleaseSummary['state'] => ({ type: 'ready', open_questions, open_questions_can_change: false, all_packages_known: true });
const buildProjectProduct = (name: string, fields: Partial<ProjectProduct> = {}): ProjectProduct => ({
  id: `${name}-id`, name, task: 'edge', task_display_name: 'Edge devices', next_release_branch: 'main', builds_next_release_branch: true,
  newest_release: buildReleaseSummary({ id: `${name}-newest` }), next_release: null, older_releases_to_fix: 0, ...fields,
});

function render(answer: Observable<ProjectProduct[]>, permissions: Permission[] = []) {
  const listProjectProducts = vi.fn(() => answer);
  const project = { name: 'acme', display_name: 'Acme', managed: true, permissions };
  TestBed.configureTestingModule({
    imports: [ProjectReleasesComponent],
    providers: [
      provideRouter([]),
      { provide: ActivatedRoute, useValue: { snapshot: { paramMap: convertToParamMap({ project: 'acme' }), data: { projectAccess: { project } } }, data: of({ projectAccess: { project } }) } },
      { provide: BreadcrumbsService, useValue: { project: () => [] } },
      { provide: SbomApiService, useValue: { listProjectProducts } },
    ],
  });
  const fixture = TestBed.createComponent(ProjectReleasesComponent);
  fixture.detectChanges();
  const page = fixture.nativeElement as HTMLElement;
  const rows = [...page.querySelectorAll<HTMLElement>('gr-entry-row')];
  return { page, rows, listProjectProducts };
}

const cell = (row: HTMLElement, name: string) => clean(row.querySelector(`.entry-row__${name}`));
const hrefs = (root: HTMLElement) => [...root.querySelectorAll('a')].map((link) => link.getAttribute('href'));

describe('ProjectReleasesComponent', () => {
  it('shows one row for each product with its task, newest release and next release', () => {
    const newest_release = buildReleaseSummary({ id: 'r7', changed_since_published: true, published: { document_version: 2, published_at: '2025-12-12T10:00:00', open_questions: 0 } });
    const next_release = buildReleaseSummary({ id: 'next', version: null, state: toFix(3) });
    const { rows, listProjectProducts } = render(of([buildProjectProduct('gateway', { newest_release, next_release, older_releases_to_fix: 2 })]));
    expect(listProjectProducts).toHaveBeenCalledExactlyOnceWith('acme');
    expect(rows).toHaveLength(1);
    expect(['name', 'source', 'status', 'date', 'date-detail'].map((name) => cell(rows[0], name))).toEqual([
      'gateway', 'Edge devices', '2.4.0 Complete', 'Published Dec 12, 2025', 'SBOM 2 · Changed since',
    ]);
    expect(cell(rows[0], 'description')).toBe('Next release 3 to fix 2 older releases to fix');
    expect(hrefs(rows[0])).toEqual([
      '/project/acme/task/edge/releases', '/project/acme/task/edge/releases/gateway-id/r7', '/project/acme/task/edge/releases/gateway-id/next',
    ]);
  });

  it('shows a release without an open question but with an unknown package as incomplete', () => {
    const incomplete = { ...toFix(0), all_packages_known: false } as ReleaseSummary['state'];
    const { rows } = render(of([
      buildProjectProduct('complete'),
      buildProjectProduct('unknown', { newest_release: buildReleaseSummary({ state: incomplete }), next_release: buildReleaseSummary({ version: null, state: incomplete }) }),
    ]));
    expect(rows.map((row) => cell(row, 'status'))).toEqual(['2.4.0 Incomplete Not published', '2.4.0 Complete Not published']);
    expect(cell(rows[0], 'description')).toBe('Next release Incomplete');
  });

  it('starts with the products that need a fix', () => {
    const { rows } = render(of([
      buildProjectProduct('complete'),
      buildProjectProduct('failed', { newest_release: buildReleaseSummary({ state: { type: 'failed', failure: 'ReadingError', message: 'no answer' } }) }),
      buildProjectProduct('new', { newest_release: null, next_release: buildReleaseSummary({ version: null, state: { type: 'waiting', no_worker: false } }) }),
      buildProjectProduct('older', { older_releases_to_fix: 1 }),
      buildProjectProduct('published-incomplete', { newest_release: buildReleaseSummary({ state: { ...toFix(0), all_packages_known: false } as ReleaseSummary['state'], published: { document_version: 1, published_at: '2025-12-12T10:00:00', open_questions: 0 } }) }),
      buildProjectProduct('open', { newest_release: buildReleaseSummary({ state: toFix(12) }) }),
    ]));
    expect(rows.map((row) => cell(row, 'name'))).toEqual(['failed', 'older', 'open', 'complete', 'new', 'published-incomplete']);
    expect(rows.map((row) => cell(row, 'status'))).toEqual(['2.4.0 Failed Not published', '2.4.0 Complete Not published', '2.4.0 12 to fix Not published', '2.4.0 Complete Not published', 'No release', '2.4.0 Incomplete']);
  });

  it.each<{ viewer: string; permissions: Permission[]; targets: string[] }>([
    { viewer: 'an editor', permissions: ['editProducts'], targets: ['/project/acme'] },
    { viewer: 'a person without edit permission', permissions: ['viewProject'], targets: [] },
  ])('links $viewer from the empty page to $targets', ({ permissions, targets }) => {
    const { page } = render(of([]), permissions);
    expect(page.textContent).toContain('No release yet');
    expect(hrefs(page.querySelector('gr-empty-state')!)).toEqual(targets);
  });

  it('shows a failed load', () => {
    const { page } = render(throwError(() => new Error('no connection')));
    expect(page.textContent).toContain('Failed to load releases');
    expect(page.textContent).not.toContain('No release yet');
  });
});
