/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { environment } from '@environments/environment';
import { SbomApiService } from './sbom-api.service';

const api = environment.apiUrl;

describe('SbomApiService questions of a release', () => {
  let service: SbomApiService;
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({ providers: [provideHttpClient(), provideHttpClientTesting()] });
    service = TestBed.inject(SbomApiService);
    http = TestBed.inject(HttpTestingController);
  });

  afterEach(() => http.verify());

  it('loads the page data and one package by its id with special characters', () => {
    service.getReleaseSbom('r1').subscribe();
    http.expectOne(`${api}/releases/r1/sbom`);
    service.getReleasePackage('r1', '@scope/a b@1.0').subscribe();
    const { url } = http.expectOne((request) => request.url.startsWith(`${api}/releases/r1/packages?`)).request;
    expect(new URLSearchParams(url.split('?')[1]).get('id')).toBe('@scope/a b@1.0');
  });

  it('saves and undoes answers for the version of the SBOM that the page shows', () => {
    const answers = [{ package: 'ring@0.17.8', field: 'license' as const, value: 'ISC' }];
    const seen = { evaluation: 'e1', change_key: 'a-b' };
    service.saveAnswers('r1', { answers, ...seen }).subscribe();
    expect(http.expectOne({ method: 'POST', url: `${api}/releases/r1/answers` }).request.body).toEqual({ answers, ...seen });
    service.undoAnswers('r1', 'g1', seen).subscribe();
    expect(http.expectOne({ method: 'POST', url: `${api}/releases/r1/answers/g1/undo` }).request.body).toEqual(seen);
  });

  it('uploads an SBOM as a form and leaves out an empty reason', () => {
    const file = new File(['{}'], 'supplier.cdx.json');
    service.uploadContents('r1', { file, package: 'blob@1', question: '', evaluation: 'e1', change_key: 'a-b', reason: null }).subscribe();
    const body = http.expectOne({ method: 'POST', url: `${api}/releases/r1/uploaded-contents` }).request.body as FormData;
    expect([...body.keys()]).toEqual(['file', 'package', 'question', 'evaluation', 'change_key']);
    expect((body.get('file') as File).name).toBe('supplier.cdx.json');
  });

  it('previews an uploaded SBOM without a package', () => {
    service.previewSbomFile('r1', new File(['{}'], 'supplier.cdx.json')).subscribe();
    const body = http.expectOne({ method: 'POST', url: `${api}/releases/r1/uploaded-contents/preview` }).request.body as FormData;
    expect([...body.keys()]).toEqual(['file']);
  });

  it('previews columns of a file in the release and of a sample file', () => {
    service.previewLockFile('r1', { package: 'gateway@1', file: 'custom.lock' }).subscribe();
    http.expectOne({ method: 'POST', url: `${api}/releases/r1/lock-file-preview` });
    const settings = { separator: 'whitespace' as const, columns: ['name' as const, 'version' as const] };
    service.previewSampleLockFile('acme', new File(['a 1'], 'custom.lock'), settings).subscribe();
    const body = http.expectOne({ method: 'POST', url: `${api}/projects/acme/lock-file-preview` }).request.body as FormData;
    expect(JSON.parse(body.get('settings') as string)).toEqual(settings);
  });

  it('looks up public packages, changes readers, own licenses and the manufacturer', () => {
    service.lookUpLicenses('r1', ['ring@0.17.8']).subscribe();
    expect(http.expectOne(`${api}/releases/r1/license-lookup`).request.body).toEqual({ packages: ['ring@0.17.8'] });
    service.updateLockFileParser('acme', 'p1', { name: 'Acme columns' }).subscribe();
    http.expectOne({ method: 'PATCH', url: `${api}/projects/acme/lock-file-parsers/p1` });
    service.createCustomLicense('acme', { license_ref: 'LicenseRef-acme-Firmware', name: 'Firmware', text: 'text' }).subscribe();
    http.expectOne({ method: 'POST', url: `${api}/projects/acme/custom-licenses` });
    service.saveManufacturer('acme', { name: 'Acme GmbH' }).subscribe();
    expect(http.expectOne({ method: 'PUT', url: `${api}/projects/acme/manufacturer` }).request.body).toEqual({ name: 'Acme GmbH' });
  });
});
