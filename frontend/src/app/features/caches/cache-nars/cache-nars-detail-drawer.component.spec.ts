/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { SimpleChange } from '@angular/core';
import { of } from 'rxjs';
import { CachesService } from '@core/services/caches.service';
import { NarDetail, NarSummary } from '@core/models';
import { CacheNarsDetailDrawerComponent } from './cache-nars-detail-drawer.component';

const SUMMARY = {
  hash: 'abc123',
  store_path: '/nix/store/abc123-hello',
  package: 'hello',
  nar_size: 1024,
  file_size: 512,
  created_at: '2026-10-05T10:00:00',
  last_fetched_at: null,
} as NarSummary;

const DETAIL: NarDetail = {
  ...SUMMARY,
  references: [],
  fetch_count: 0,
  signed: true,
  retaining_project_tasks: [
    { project: 'web', project_display_name: 'Web', task: 'main', task_display_name: '' },
  ],
  retaining_project_tasks_truncated: false,
  extra_nar_hashes: [],
  file_hashes: [],
  file_hashes_truncated: false,
};

const HASHED: NarDetail = {
  ...DETAIL,
  nar_hash: 'sha256:0abc',
  extra_nar_hashes: [
    { algorithm: 'blake3', digest: 'b3digest' },
    { algorithm: 'sha512', digest: 'sha512digest' },
  ],
  file_hashes: [{ file_path: 'bin/hello', hashes: [{ algorithm: 'md5', digest: 'md5digest' }] }],
};

function open(detail: NarDetail): HTMLElement {
  TestBed.configureTestingModule({
    imports: [CacheNarsDetailDrawerComponent],
    providers: [provideRouter([]), { provide: CachesService, useValue: { getCacheNar: () => of(detail) } }],
  });
  const fixture = TestBed.createComponent(CacheNarsDetailDrawerComponent);
  fixture.componentInstance.cacheName = 'main';
  fixture.componentInstance.summary = SUMMARY;
  fixture.componentInstance.ngOnChanges({ summary: new SimpleChange(null, SUMMARY, true) });
  fixture.detectChanges();
  return document.body;
}

describe('CacheNarsDetailDrawerComponent kept by', () => {
  it('links each project and task that keeps the package', () => {
    const list = open(DETAIL).querySelector('[data-testid="retaining-project-tasks"]');
    const link = list?.querySelector('a');
    expect(link?.textContent?.trim()).toBe('Web / main');
    expect(link?.getAttribute('href')).toBe('/project/web/task/main');
    expect(list?.querySelector('[data-testid="retaining-project-tasks-truncated"]')).toBeNull();
  });

  it('says no visible task keeps the package when the list is empty', () => {
    const root = open({ ...DETAIL, retaining_project_tasks: [] });
    expect(root.querySelector('[data-testid="retaining-project-tasks"]')).toBeNull();
    expect(root.textContent).toContain('Kept by (0)');
    expect(root.textContent).toContain('no visible task');
  });

  it('marks the list as incomplete when the search stopped early', () => {
    const root = open({ ...DETAIL, retaining_project_tasks_truncated: true });
    expect(root.textContent).toContain('Kept by (1+)');
    expect(root.querySelector('[data-testid="retaining-project-tasks-truncated"]')).not.toBeNull();
  });
});

describe('CacheNarsDetailDrawerComponent hashes', () => {
  it('lists each extra NAR hash under the NAR hash with its algorithm', () => {
    const row = open(HASHED).querySelector('[data-testid="nar-hash"]');
    const lines = Array.from(row?.querySelectorAll('[data-testid="extra-nar-hashes"] div') ?? []);
    expect(row?.textContent).toContain('sha256:0abc');
    expect(lines.map((line) => [line.querySelector('dt')?.textContent?.trim(), line.querySelector('dd')?.textContent?.trim()])).toEqual([
      ['blake3', 'b3digest'],
      ['sha512', 'sha512digest'],
    ]);
  });

  it('keeps the file list collapsed until the summary is clicked', () => {
    const files = open(HASHED).querySelector<HTMLDetailsElement>('[data-testid="file-hashes"]');
    expect(files?.open).toBe(false);
    expect(files?.querySelector('summary')?.textContent?.trim()).toBe('Files (1)');

    files?.querySelector('summary')?.click();

    expect(files?.open).toBe(true);
    expect(files?.textContent).toContain('bin/hello');
    expect(files?.textContent).toContain('md5digest');
    expect(files?.querySelector('[data-testid="file-hashes-truncated"]')).toBeNull();
  });

  it('marks the file list as incomplete when the server cut it short', () => {
    const files = open({ ...HASHED, file_hashes_truncated: true }).querySelector('[data-testid="file-hashes"]');
    expect(files?.querySelector('summary')?.textContent?.trim()).toBe('Files (1+)');
    expect(files?.querySelector('[data-testid="file-hashes-truncated"]')).not.toBeNull();
  });

  it('adds nothing without extra hashes', () => {
    const root = open({ ...DETAIL, nar_hash: 'sha256:0abc' });
    expect(root.querySelector('[data-testid="nar-hash"]')?.textContent?.trim()).toBe('NAR hash sha256:0abc');
    expect(root.querySelector('[data-testid="extra-nar-hashes"]')).toBeNull();
    expect(root.querySelector('[data-testid="file-hashes"]')).toBeNull();
  });
});
