/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { HttpResponse } from '@angular/common/http';
import { Router, provideRouter } from '@angular/router';
import { Observable, Subject, of, throwError } from 'rxjs';
import { vi } from 'vitest';
import type { ReleaseSummary } from '@core/models';
import { EvaluationsService } from '@core/services/evaluations.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { buildReleaseSummary } from '@shared/releases/release.testing';
import { ReleaseSbomPackageBuild, createOpenOrDownloadReleaseSbom } from './open-or-download-release-sbom';

const packageBuild: ReleaseSbomPackageBuild = {
  id: 'b1',
  fileName: 'gateway',
  packageName: 'packages.x86_64-linux.gateway',
  project: 'acme',
  task: 'demo',
  evaluation: { id: 'e1', release_ready: true, status: 'Completed' },
  canEditProducts: true,
};

function setup(releases: Observable<ReleaseSummary[]> = of([])) {
  const getBuildReleases = vi.fn(() => releases);
  const downloadBuildSbom = vi.fn(() => of(new HttpResponse<Blob>({ body: null })));
  const failure = vi.fn();
  const openDialog = vi.fn();
  TestBed.configureTestingModule({
    providers: [
      provideRouter([]),
      { provide: SbomApiService, useValue: { getBuildReleases } },
      { provide: EvaluationsService, useValue: { downloadBuildSbom } },
      { provide: NotifyService, useValue: { failure } },
    ],
  });
  const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
  const openOrDownloadReleaseSbom = TestBed.runInInjectionContext(() => createOpenOrDownloadReleaseSbom(openDialog));
  const target = () => navigate.mock.calls.map(([url]) => String(url));
  return { openOrDownloadReleaseSbom, getBuildReleases, downloadBuildSbom, failure, openDialog, target };
}

describe('openOrDownloadReleaseSbom', () => {
  it('goes to the numbered release, else to the next release', () => {
    const next = buildReleaseSummary({ id: 'next', version: null });
    const numbered = buildReleaseSummary({ id: 'r240' });
    const older = buildReleaseSummary({ id: 'r239', version: '2.3.9' });
    const both = setup(of([next, numbered, older]));
    both.openOrDownloadReleaseSbom(packageBuild);
    expect(both.target()).toEqual(['/project/acme/task/demo/releases/gateway-id/r240']);

    TestBed.resetTestingModule();
    const onlyNext = setup(of([next]));
    onlyNext.openOrDownloadReleaseSbom({ ...packageBuild, canEditProducts: false });
    expect(onlyNext.target()).toEqual(['/project/acme/task/demo/releases/gateway-id/next']);
    expect(onlyNext.downloadBuildSbom).not.toHaveBeenCalled();
  });

  it('opens the dialog with the package selected', () => {
    const { openOrDownloadReleaseSbom, openDialog, downloadBuildSbom } = setup();
    openOrDownloadReleaseSbom(packageBuild);
    expect(openDialog).toHaveBeenCalledWith({
      project: 'acme',
      task: 'demo',
      evaluation: 'e1',
      packages: ['packages.x86_64-linux.gateway'],
    });
    expect(downloadBuildSbom).not.toHaveBeenCalled();
  });

  it.each([
    ['a pull request or an input update', { evaluation: { id: 'e1', release_ready: false, status: 'Completed' as const } }],
    ['a running evaluation', { evaluation: { id: 'e1', release_ready: true, status: 'Building' as const } }],
    ['a user without editProducts', { canEditProducts: false }],
    ['an evaluation that is not loaded', { evaluation: null }],
  ])('downloads for %s without a release', (_, fields) => {
    const { openOrDownloadReleaseSbom, openDialog, downloadBuildSbom, getBuildReleases } = setup();
    openOrDownloadReleaseSbom({ ...packageBuild, ...fields });
    expect(getBuildReleases).toHaveBeenCalledWith('b1');
    expect(downloadBuildSbom).toHaveBeenCalledWith('b1');
    expect(openDialog).not.toHaveBeenCalled();
  });

  it.each([
    ['a build that is no package of the task', { packageName: null }],
    ['the build requests of users', { task: 'build-request' }],
  ])('downloads for %s without asking for releases', (_, fields) => {
    const { openOrDownloadReleaseSbom, downloadBuildSbom, getBuildReleases } = setup();
    openOrDownloadReleaseSbom({ ...packageBuild, ...fields });
    expect(getBuildReleases).not.toHaveBeenCalled();
    expect(downloadBuildSbom).toHaveBeenCalledWith('b1');
  });

  it('says when the releases of the build cannot be loaded', () => {
    const { openOrDownloadReleaseSbom, failure, openDialog, downloadBuildSbom } = setup(throwError(() => new Error('offline')));
    openOrDownloadReleaseSbom(packageBuild);
    expect(failure).toHaveBeenCalledWith('Failed to open the SBOM', expect.any(Error));
    expect(openDialog).not.toHaveBeenCalled();
    expect(downloadBuildSbom).not.toHaveBeenCalled();
  });

  it('follows only the last click', () => {
    const slow = new Subject<ReleaseSummary[]>();
    const { openOrDownloadReleaseSbom, getBuildReleases, openDialog, target } = setup(slow);
    openOrDownloadReleaseSbom(packageBuild);
    getBuildReleases.mockReturnValue(of([]));
    openOrDownloadReleaseSbom({ ...packageBuild, id: 'b2', packageName: 'packages.x86_64-linux.cli' });
    slow.next([buildReleaseSummary()]);
    expect(target()).toEqual([]);
    expect(openDialog).toHaveBeenCalledTimes(1);
  });
});
