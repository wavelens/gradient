/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { HttpResponse } from '@angular/common/http';
import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { ApiService } from './api.service';
import { apiPath, appendQueryParams } from './api-path';
import {
  BuildAttemptResponse,
  BuildProduct,
  EvaluationResponse,
  EvaluationFailureSummary,
  EvaluationMessageResponse,
  PaginatedBuilds,
  BuildWithOutputs,
  BuildGraph,
  ClosureGraph,
  GraphDirection,
} from '@core/models';

/** True for products that should open inline in a browser tab rather than triggering a download. */
export function isHtmlArtefact(p: BuildProduct): boolean {
  return p.subtype === 'html' || p.file_type === 'html';
}

@Injectable({ providedIn: 'root' })
export class EvaluationsService {
  private api = inject(ApiService);

  getEvaluation(id: string): Observable<EvaluationResponse> {
    return this.api.get<EvaluationResponse>(apiPath`evals/${id}`);
  }

  getEvaluationSummary(id: string): Observable<EvaluationFailureSummary> {
    return this.api.get<EvaluationFailureSummary>(apiPath`evals/${id}/summary`);
  }

  getEvaluationMessages(evalId: string): Observable<EvaluationMessageResponse[]> {
    return this.api.get<EvaluationMessageResponse[]>(apiPath`evals/${evalId}/messages`);
  }

  abortEvaluation(id: string, force = false): Observable<string> {
    return this.api.post<string>(apiPath`evals/${id}`, { method: force ? 'force_abort' : 'abort' });
  }

  prioritizeEvaluation(id: string): Observable<string> {
    return this.api.post<string>(apiPath`evals/${id}/prioritize`);
  }

  retryEvaluation(id: string): Observable<string> {
    return this.api.post<string>(apiPath`evals/${id}/retry`);
  }

  getBuilds(evaluationId: string, limit?: number, offset?: number, scope?: string): Observable<PaginatedBuilds> {
    return this.api.get<PaginatedBuilds>(
      appendQueryParams(apiPath`evals/${evaluationId}/builds`, { limit, offset, scope: scope || undefined }),
    );
  }

  getBuild(buildId: string): Observable<BuildWithOutputs> {
    return this.api.get<BuildWithOutputs>(apiPath`builds/${buildId}`);
  }

  getBuildAttempts(buildId: string): Observable<BuildAttemptResponse[]> {
    return this.api.get<BuildAttemptResponse[]>(apiPath`builds/${buildId}/attempts`);
  }

  downloadBuildSbom(buildId: string): Observable<HttpResponse<Blob>> {
    return this.api.getBlob(apiPath`builds/${buildId}/sbom`);
  }

  prioritizeBuild(buildId: string): Observable<string> {
    return this.api.post<string>(apiPath`builds/${buildId}/prioritize`);
  }

  abortBuild(buildId: string): Observable<string> {
    return this.api.post<string>(apiPath`builds/${buildId}/abort`);
  }

  retryBuild(buildId: string): Observable<string> {
    return this.api.post<string>(apiPath`builds/${buildId}/retry`);
  }

  getBuildLog(buildId: string): Observable<string> {
    return this.api.get<string>(apiPath`builds/${buildId}/log?format=plain`);
  }

  getBuildGraph(buildId: string, direction: GraphDirection = 'build_dependencies', maxDepth?: number): Observable<BuildGraph> {
    return this.api.get<BuildGraph>(appendQueryParams(apiPath`builds/${buildId}/graph`, { direction, max_depth: maxDepth }));
  }

  getBuildClosure(buildId: string): Observable<ClosureGraph> {
    return this.api.get<ClosureGraph>(apiPath`builds/${buildId}/closure`);
  }

  getEvalClosure(evalId: string): Observable<ClosureGraph> {
    return this.api.get<ClosureGraph>(apiPath`evals/${evalId}/closure`);
  }

  getBuildRuntimeClosure(buildId: string): Observable<ClosureGraph> {
    return this.api.get<ClosureGraph>(apiPath`builds/${buildId}/runtime-closure`);
  }

  getEvalRuntimeClosure(evalId: string): Observable<ClosureGraph> {
    return this.api.get<ClosureGraph>(apiPath`evals/${evalId}/runtime-closure`);
  }

  getBuildDownloads(buildId: string): Observable<BuildProduct[]> {
    return this.api.get<BuildProduct[]>(apiPath`builds/${buildId}/downloads`);
  }

  getDownloadToken(buildId: string): Observable<string> {
    return this.api.get<string>(apiPath`builds/${buildId}/download-token`);
  }
}
