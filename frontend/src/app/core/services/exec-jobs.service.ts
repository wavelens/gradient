/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { environment } from '@environments/environment';
import { ApiService } from './api.service';
import { apiPath, appendQueryParams } from './api-path';
import { ExecJobLog, ExecJobMetricsResponse, ExecJobOutputView, ExecJobPullRequestView, ExecJobResponse, ExecJobSummary } from '@core/models';

const maxLogBytesPerRequest = 4 * 1024 * 1024;

@Injectable({ providedIn: 'root' })
export class ExecJobsService {
  private api = inject(ApiService);

  forEvaluation(evaluation: string): Observable<ExecJobSummary[]> {
    return this.api.get<ExecJobSummary[]>(apiPath`evals/${evaluation}/exec`);
  }

  get(job: string): Observable<ExecJobResponse> {
    return this.api.get<ExecJobResponse>(apiPath`exec/${job}`);
  }

  logAfter(job: string, offset?: number, attempt?: number, node?: number): Observable<ExecJobLog> {
    return this.api.get<ExecJobLog>(appendQueryParams(apiPath`exec/${job}/log`, { attempt, node, offset, limit: maxLogBytesPerRequest }));
  }

  getJobAttemptMetrics(job: string, attempt: number | null, node: number | null): Observable<ExecJobMetricsResponse> {
    return this.api.get<ExecJobMetricsResponse>(appendQueryParams(apiPath`exec/${job}/metrics`, { attempt, node }));
  }

  outputs(job: string, node?: number): Observable<ExecJobOutputView[]> {
    return this.api.get<ExecJobOutputView[]>(appendQueryParams(apiPath`exec/${job}/outputs`, { node }));
  }

  outputUrl(job: string, path: string, node?: number): string {
    const encoded = path.split('/').map(encodeURIComponent).join('/');
    return `${environment.apiUrl}/exec/${job}/outputs/${encoded}${node === undefined ? '' : `?node=${node}`}`;
  }

  pullRequests(job: string): Observable<ExecJobPullRequestView[]> {
    return this.api.get<ExecJobPullRequestView[]>(apiPath`exec/${job}/pull-requests`);
  }

  abort(job: string, force = false): Observable<string> {
    return this.api.post<string>(apiPath`exec/${job}/abort`, { force });
  }

  run(job: string): Observable<string> {
    return this.api.post<string>(apiPath`exec/${job}/run`);
  }

  keepVmRunning(job: string): Observable<string> {
    return this.api.post<string>(apiPath`exec/${job}/keep-vm-running`);
  }

  letVmStop(job: string): Observable<string> {
    return this.api.delete<string>(apiPath`exec/${job}/keep-vm-running`);
  }
}
