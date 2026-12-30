/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { HttpHeaders, HttpResponse } from '@angular/common/http';
import { TestBed } from '@angular/core/testing';
import { of, throwError } from 'rxjs';
import type { ReleaseSummary } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { EvaluationsService } from '@core/services/evaluations.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { buildReleasePackage, buildReleaseSummary } from '@shared/releases/release.testing';
import { releaseSbomPageTestActions } from './release-sbom-page-actions.testing';
import { SbomDownloadMenuComponent } from './sbom-download-menu.component';

const { clean, press, removeDialogs, settle } = releaseSbomPageTestActions;
const published = { document_version: 2, published_at: '2026-12-12T10:00:00', open_questions: 0 };

async function show(fields: Partial<ReleaseSummary> = {}) {
  const file = () => of(new HttpResponse({ body: new Blob(['{}']), headers: new HttpHeaders() }));
  const api = {
    downloadReleaseSbomDraft: vi.fn(file),
    downloadSbomFile: vi.fn(file),
    loadAllEntryPoints: vi.fn(() => of([buildReleasePackage('gateway'), buildReleasePackage('gateway-cli'), buildReleasePackage('tests')])),
  };
  const evaluations = { downloadBuildSbom: vi.fn(file) };
  const notify = { failure: vi.fn() };
  TestBed.configureTestingModule({
    imports: [SbomDownloadMenuComponent],
    providers: [{ provide: SbomApiService, useValue: api }, { provide: EvaluationsService, useValue: evaluations }, { provide: NotifyService, useValue: notify }],
  });
  const fixture = TestBed.createComponent(SbomDownloadMenuComponent);
  fixture.componentRef.setInput('project', 'acme');
  fixture.componentRef.setInput('task', 'gateway');
  fixture.componentRef.setInput('release', buildReleaseSummary(fields));
  await settle(fixture);
  const host = fixture.nativeElement as HTMLElement;
  if (clean(host)) await press(fixture, host, 'Download');
  return { fixture, api, evaluations, notify, host };
}

const menu = () => document.querySelector<HTMLElement>('.cdk-overlay-container')!;
const items = () => [...menu().querySelectorAll('[role=menuitem]')].map(clean);

describe('SbomDownloadMenuComponent', () => {
  let saved: string[];

  beforeEach(() => {
    saved = [];
    vi.stubGlobal('URL', Object.assign(URL, { createObjectURL: () => 'blob:sbom', revokeObjectURL: () => undefined }));
    vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(function (this: HTMLAnchorElement) {
      saved.push(this.download);
    });
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    removeDialogs();
  });

  it('Download gives the published files without changes, else a draft and says which', async () => {
    const { fixture, api } = await show({ published });
    expect(items()).toEqual(['CycloneDX, SBOM 2', 'SPDX, SBOM 2', 'Plain SBOM of this build']);
    await press(fixture, menu(), 'SPDX, SBOM 2');
    expect(api.downloadSbomFile).toHaveBeenCalledExactlyOnceWith('r1', 2, 'spdx');
    expect(saved).toEqual(['sbom-2.4.0.spdx.json']);
  });

  it.each([
    ['after a change', { published, changed_since_published: true }],
    ['before the first publish', {}],
  ])('offers a draft %s', async (_name, fields) => {
    const { fixture, api } = await show(fields);
    expect(items()).toEqual(['CycloneDX (draft)', 'SPDX (draft)', 'Plain SBOM of this build']);
    await press(fixture, menu(), 'CycloneDX (draft)');
    expect(api.downloadReleaseSbomDraft).toHaveBeenCalledExactlyOnceWith('r1', 'cyclonedx');
  });

  it('its last item is Plain SBOM of this build, one file for each package of the release', async () => {
    const { fixture, evaluations } = await show({ packages: ['packages.x86_64-linux.gateway', 'packages.x86_64-linux.gateway-cli'] });
    expect(items().at(-1)).toBe('Plain SBOM of this build');
    await press(fixture, menu(), 'Plain SBOM of this build');
    expect(evaluations.downloadBuildSbom.mock.calls).toEqual([['build-gateway'], ['build-gateway-cli']]);
    expect(saved).toEqual(['gateway-sbom.cdx.json', 'gateway-cli-sbom.cdx.json']);
  });

  it('has only the plain SBOM while the packages are read for the first time', async () => {
    await show({ state: { type: 'reading', done: 1, total: 3 } });
    expect(items()).toEqual(['Plain SBOM of this build']);
  });

  it('keeps the published files while the release is read again', async () => {
    await show({ published, changed_since_published: true, state: { type: 'reading', done: 1, total: 3 } });
    expect(items()).toEqual(['CycloneDX, SBOM 2', 'SPDX, SBOM 2', 'Plain SBOM of this build']);
  });

  it('is hidden without a build', async () => {
    const { host } = await show({ evaluation: null, state: { type: 'no_finished_build' } });
    expect(clean(host)).toBe('');
  });

  it('names a failed download', async () => {
    const { fixture, api, notify } = await show();
    const error = new ApiError('Busy', 503);
    api.downloadReleaseSbomDraft.mockReturnValue(throwError(() => error));
    await press(fixture, menu(), 'SPDX (draft)');
    expect(notify.failure).toHaveBeenCalledExactlyOnceWith('Failed to download the SBOM', error);
  });
});
