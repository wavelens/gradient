/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { inject } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { Router } from '@angular/router';
import { EMPTY, Subject, catchError, map, switchMap } from 'rxjs';
import type { EvaluationSummary, ReleaseSummary } from '@core/models';
import { EvaluationsService } from '@core/services/evaluations.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { saveResponse } from '@shared/download';
import { links } from '@shared/routing';
import { canReleaseEvaluation } from './build-actions';

export interface CreateReleaseInput {
  project: string;
  task: string;
  product?: string;
  evaluation?: string;
  packages?: string[];
}

export interface ReleaseSbomPackageBuild {
  id: string;
  fileName: string;
  packageName: string | null;
  project: string;
  task: string;
  evaluation: Pick<EvaluationSummary, 'id' | 'release_ready' | 'status'> | null;
  canEditProducts: boolean;
}

export function createDownloadBuildSbom(): (build: Pick<ReleaseSbomPackageBuild, 'id' | 'fileName'>) => void {
  const evaluations = inject(EvaluationsService);
  const notify = inject(NotifyService);
  return ({ id, fileName }) =>
    evaluations.downloadBuildSbom(id).subscribe({
      next: (response) => saveResponse(response, `${fileName}-sbom.cdx.json`),
      error: (error: unknown) => notify.failure('Failed to download SBOM', error),
    });
}

export function createOpenOrDownloadReleaseSbom(openDialog: (input: CreateReleaseInput) => void): (build: ReleaseSbomPackageBuild) => void {
  const sbom = inject(SbomApiService);
  const router = inject(Router);
  const notify = inject(NotifyService);
  const downloadBuildSbom = createDownloadBuildSbom();
  const packageBuilds = new Subject<ReleaseSbomPackageBuild>();

  const openReleaseOrDialog = (build: ReleaseSbomPackageBuild, releases: ReleaseSummary[]) => {
    const { project, task, evaluation, packageName } = build;
    const release = releases.find(({ version }) => version) ?? releases[0];
    if (release) {
      router.navigateByUrl(links.release(project, task, release.product, release.id));
    } else if (packageName && evaluation?.release_ready && canReleaseEvaluation(evaluation.status) && build.canEditProducts) {
      openDialog({ project, task, evaluation: evaluation.id, packages: [packageName] });
    } else {
      downloadBuildSbom(build);
    }
  };

  packageBuilds.pipe(
    switchMap((build) => sbom.getBuildReleases(build.id).pipe(
      map((releases) => ({ build, releases })),
      catchError((error: unknown) => {
        notify.failure('Failed to open the SBOM', error);
        return EMPTY;
      }),
    )),
    takeUntilDestroyed(),
  ).subscribe(({ build, releases }) => openReleaseOrDialog(build, releases));

  return (build) => {
    if (build.packageName && build.task !== 'build-request') packageBuilds.next(build);
    else downloadBuildSbom(build);
  };
}
