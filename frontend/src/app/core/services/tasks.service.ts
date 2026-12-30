/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { HttpResponse } from '@angular/common/http';
import { ApiService } from './api.service';
import { apiPath, appendQueryParams } from './api-path';
import {
  CheckRepositoryRequest,
  CreatedEntityResponse,
  Paginated,
  AttributeRulesResponse,
  SetAttributeRuleRequest,
  TaskResponse,
  TaskDetailsResponse,
  PaginatedEntryPoints,
  EvaluationSummary,
  EvaluateRequest,
  TaskMetricsResponse,
  EntryPointMetricsResponse,
  MakeTaskRequest,
  PathRule,
  PatchTaskRequest,
  TaskRepositoryResponse,
  TaskRepositoryConnectionAndCommitStatusPatchRequest,
  TaskCommitStatusPostAttempt,
  RepositoryAccessCheckRequest,
  DuplicateTaskRequest,
  TaskChannelResponse,
  PendingForkCommit,
  TransferSkipped,
} from '@core/models';

@Injectable({ providedIn: 'root' })
export class TasksService {
  private api = inject(ApiService);

  checkTaskNameAvailable(project: string, name: string): Observable<boolean> {
    return this.api.get<boolean>(apiPath`projects/${project}/task-name-available?name=${name}`);
  }

  getTasks(project: string, page = 1, perPage = 50): Observable<Paginated<TaskResponse[]>> {
    return this.api.get<Paginated<TaskResponse[]>>(apiPath`tasks/${project}?page=${page}&per_page=${perPage}`);
  }

  getTask(project: string, task: string): Observable<TaskDetailsResponse> {
    return this.api.get<TaskDetailsResponse>(apiPath`tasks/${project}/${task}/details`);
  }

  getTaskInfo(project: string, task: string): Observable<TaskResponse> {
    return this.api.get<TaskResponse>(apiPath`tasks/${project}/${task}`);
  }

  createTask(
    project: string,
    data: MakeTaskRequest
  ): Observable<CreatedEntityResponse> {
    return this.api.put<CreatedEntityResponse>(apiPath`tasks/${project}`, data);
  }

  updateTask(
    project: string,
    task: string,
    data: PatchTaskRequest
  ): Observable<string> {
    return this.api.patch<string>(apiPath`tasks/${project}/${task}`, data);
  }

  getAttributeRules(project: string, task: string): Observable<AttributeRulesResponse[]> {
    return this.api.get<AttributeRulesResponse[]>(apiPath`tasks/${project}/${task}/attribute-rules`);
  }

  getAttributeRule(project: string, task: string, id: string): Observable<PathRule[]> {
    return this.api.get<PathRule[]>(apiPath`tasks/${project}/${task}/attribute-rules/${id}`);
  }

  setAttributeRule(project: string, task: string, data: SetAttributeRuleRequest): Observable<string> {
    return this.api.put<string>(apiPath`tasks/${project}/${task}/attribute-rules`, data);
  }

  deleteTask(project: string, task: string, publishedSbomCount: number): Observable<string> {
    return this.api.delete<string>(appendQueryParams(apiPath`tasks/${project}/${task}`, { delete_published_sboms: publishedSbomCount || undefined }));
  }

  deleteTaskEvaluationsBeforeDate(project: string, task: string, before: string): Observable<number> {
    return this.api.delete<number>(apiPath`tasks/${project}/${task}/evaluations?before=${before}`);
  }

  getEntryPoints(project: string, task: string, evaluationId?: string, limit?: number, offset?: number, search?: string): Observable<PaginatedEntryPoints> {
    return this.api.get<PaginatedEntryPoints>(
      appendQueryParams(apiPath`tasks/${project}/${task}/entry-points`, {
        evaluation_id: evaluationId || undefined,
        limit,
        offset,
        search: search || undefined,
      }),
    );
  }

  getEvaluations(project: string, task: string, limit?: number, before?: string): Observable<EvaluationSummary[]> {
    return this.api.get<EvaluationSummary[]>(
      appendQueryParams(apiPath`tasks/${project}/${task}/evaluations`, { limit: limit || undefined, before: before || undefined }),
    );
  }

  getEvaluationsByIds(project: string, task: string, ids: string[]): Observable<EvaluationSummary[]> {
    return this.api.get<EvaluationSummary[]>(
      appendQueryParams(apiPath`tasks/${project}/${task}/evaluations`, { evaluation_ids: ids.join(',') }),
    );
  }

  startEvaluation(project: string, task: string, request: EvaluateRequest = {}): Observable<CreatedEntityResponse> {
    const body = request.commit || request.walk === 'full' ? request : undefined;
    return this.api.post<CreatedEntityResponse>(apiPath`tasks/${project}/${task}/evaluate`, body);
  }

  abortEvaluation(project: string, task: string, evaluationId: string): Observable<string> {
    return this.api.post<string>(apiPath`evals/${evaluationId}`, { method: 'abort' });
  }

  transferOwnership(project: string, task: string, targetProject: string): Observable<TransferSkipped> {
    return this.api.post<TransferSkipped>(apiPath`tasks/${project}/${task}/transfer`, { project: targetProject });
  }

  activateTask(project: string, task: string): Observable<string> {
    return this.api.post<string>(apiPath`tasks/${project}/${task}/active`);
  }

  checkRepository(project: string, task: string, repository: string): Observable<string> {
    const body: CheckRepositoryRequest = { repository };
    return this.api.post<string>(apiPath`tasks/${project}/${task}/check-repository`, body);
  }

  listCommitsWaitingForApproval(project: string, task: string): Observable<PendingForkCommit[]> {
    return this.api.get<PendingForkCommit[]>(apiPath`tasks/${project}/${task}/pull-request-approvals`);
  }

  approvePullRequestCommit(project: string, task: string, approval: string): Observable<string> {
    return this.api.post<string>(apiPath`tasks/${project}/${task}/pull-request-approvals/${approval}/approve`);
  }

  getTaskChannel(project: string, task: string): Observable<TaskChannelResponse> {
    return this.api.get<TaskChannelResponse>(apiPath`tasks/${project}/${task}/channel`);
  }

  getRepository(project: string, task: string): Observable<TaskRepositoryResponse> {
    return this.api.get<TaskRepositoryResponse>(apiPath`tasks/${project}/${task}/repository`);
  }

  testRepositoryCloneAccess(project: string, repository: string): Observable<string> {
    const body: RepositoryAccessCheckRequest = { repository };
    return this.api.post<string>(apiPath`projects/${project}/repository-check`, body);
  }

  duplicateTask(project: string, task: string, body: DuplicateTaskRequest): Observable<CreatedEntityResponse> {
    return this.api.post<CreatedEntityResponse>(apiPath`tasks/${project}/${task}/duplicate`, body);
  }

  updateTaskRepositoryConnection(
    project: string,
    task: string,
    body: TaskRepositoryConnectionAndCommitStatusPatchRequest,
  ): Observable<TaskRepositoryResponse> {
    return this.api.patch<TaskRepositoryResponse>(apiPath`tasks/${project}/${task}/repository`, body);
  }

  resendFailedCommitStatus(project: string, task: string, id: string): Observable<null> {
    return this.api.post<null>(apiPath`tasks/${project}/${task}/repository/status-posts/${id}/resend`);
  }

  postPendingTestCommitStatus(project: string, task: string): Observable<TaskCommitStatusPostAttempt> {
    return this.api.post<TaskCommitStatusPostAttempt>(apiPath`tasks/${project}/${task}/repository/status-test`);
  }

  installWebhook(project: string, task: string): Observable<string> {
    return this.api.post<string>(apiPath`tasks/${project}/${task}/repository/install-webhook`);
  }

  installDeployKey(project: string, task: string): Observable<string> {
    return this.api.post<string>(apiPath`tasks/${project}/${task}/repository/install-deploy-key`);
  }

  deactivateTask(project: string, task: string): Observable<string> {
    return this.api.delete<string>(apiPath`tasks/${project}/${task}/active`);
  }

  getTaskMetrics(project: string, task: string): Observable<TaskMetricsResponse> {
    return this.api.get<TaskMetricsResponse>(apiPath`metrics/tasks/${project}/${task}/evaluations`);
  }

  getEntryPointMetrics(project: string, task: string, eval_attr: string): Observable<EntryPointMetricsResponse> {
    return this.api.get<EntryPointMetricsResponse>(
      apiPath`metrics/tasks/${project}/${task}/entry-point?eval=${eval_attr}`
    );
  }

  /// The dialog asks what to include; the endpoint asks what to anonymise. The
  /// inversion lives here so no double negative reaches the UI.
  downloadReport(evaluationId: string, options: ReportOptions): Observable<HttpResponse<Blob>> {
    return this.api.getBlob(
      appendQueryParams(apiPath`evals/${evaluationId}/report`, {
        anonymize_identities: !options.include_identities,
        anonymize_packages: !options.include_packages,
        include_logs: options.include_logs,
        include_instance: options.include_instance,
        include_exec: options.include_exec,
      }),
    );
  }
}

export interface ReportOptions {
  include_identities: boolean;
  include_packages: boolean;
  include_logs: boolean;
  include_instance: boolean;
  include_exec: boolean;
}

