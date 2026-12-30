/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { environment } from '@environments/environment';
import type { EntryPointSummary } from '@core/models';
import { SbomApiService } from './sbom-api.service';

describe('SbomApiService', () => {
  function setup() {
    TestBed.configureTestingModule({ providers: [provideHttpClient(), provideHttpClientTesting()] });
    return { service: TestBed.inject(SbomApiService), http: TestBed.inject(HttpTestingController) };
  }

  it('asks for the evaluations that can become a release and leaves out unfinished ones', () => {
    const { service, http } = setup();
    let listed: string[] = [];
    service.listFinishedReleaseReadyEvaluations('acme', 'web').subscribe((evaluations) => (listed = evaluations.map((e) => e.id)));
    const request = http.expectOne((r) => r.url.startsWith(`${environment.apiUrl}/tasks/acme/web/evaluations?release_ready=true`));
    const statuses = ['Building', 'Failed', 'Aborted', 'Completed', 'Queued'];
    request.flush({ error: false, message: statuses.map((status) => ({ id: status, status })) });
    expect(listed).toEqual(['Failed', 'Completed']);
  });

  it('loads every page of the packages, however many the server returns at once', () => {
    const { service, http } = setup();
    const packages = Array.from({ length: 60 }, (_, i) => ({ id: `ep${i}` }) as EntryPointSummary);
    let loaded: EntryPointSummary[] = [];
    service.loadAllEntryPoints('acme', 'web', 'e1').subscribe((entryPoints) => (loaded = entryPoints));
    for (const offset of [0, 25, 50]) {
      const request = http.expectOne((r) => new URLSearchParams(r.url.split('?')[1]).get('offset') === String(offset));
      expect(request.request.url).toContain('evaluation_id=e1');
      request.flush({ error: false, message: { entry_points: packages.slice(offset, offset + 25), total: 60, failed_attributes: [] } });
    }
    expect(loaded).toEqual(packages);
    http.verify();
  });

  it('sends each tag pattern on its own', () => {
    const { service, http } = setup();
    service.getTagBuilds('acme', 'web', ['v*', '!*-rc*']).subscribe();
    const request = http.expectOne((r) => r.url.includes('/tag-builds'));
    expect(new URLSearchParams(request.request.url.split('?')[1]).getAll('pattern')).toEqual(['v*', '!*-rc*']);
  });

  it('loads the newest answers first and older ones by the last known group', () => {
    const { service, http } = setup();
    service.listAnswerGroupsBefore('r1').subscribe();
    service.listAnswerGroupsBefore('r1', 'g200').subscribe();
    http.expectOne(`${environment.apiUrl}/releases/r1/answers`);
    http.expectOne(`${environment.apiUrl}/releases/r1/answers?before=g200`);
  });

  it('publishes with reason and commit', () => {
    const { service, http } = setup();
    service.publishReleaseSbom('r1', { reason: 'Supplier did not answer', commit: '3f9c1aa' }).subscribe();
    const request = http.expectOne(`${environment.apiUrl}/releases/r1/published`);
    expect(request.request.method).toBe('POST');
    expect(request.request.body).toEqual({ reason: 'Supplier did not answer', commit: '3f9c1aa' });
  });

  it('downloads a draft and a published file', () => {
    const { service, http } = setup();
    service.downloadReleaseSbomDraft('r1', 'spdx').subscribe();
    service.downloadSbomFile('r1', 2, 'cyclonedx').subscribe();
    http.expectOne(`${environment.apiUrl}/releases/r1/sbom/spdx`);
    http.expectOne(`${environment.apiUrl}/releases/r1/published/2/cyclonedx`);
  });

  it('shows a hidden release again by sending no reason', () => {
    const { service, http } = setup();
    service.setUnlistedReason('r1', null).subscribe();
    const request = http.expectOne(`${environment.apiUrl}/releases/r1/unlisted-reason`);
    expect(request.request.method).toBe('PUT');
    expect(request.request.body).toEqual({ reason: null });
  });
});
