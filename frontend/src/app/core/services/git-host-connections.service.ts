/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { ApiService } from './api.service';
import { ApiPath, apiPath, appendQueryParams } from './api-path';
import {
  CreateGitHostConnectionRequest,
  CreateRepositoryGrantRequest,
  GitHostConnectionOwner,
  GitHostConnectionResponse,
  GitHostConnectionSummary,
  GitHostConnectionTaskResponse,
  GitHostConnectionTestResponse,
  IncomingWebhookDeliveryResponse,
  PendingInstallation,
  PatchGitHostConnectionRequest,
  RepositoryGrantResponse,
} from '@core/models';

export function getOwnerGitHostConnectionsPathPrefix(owner: GitHostConnectionOwner): ApiPath {
  switch (owner.type) {
    case 'instance':
      return apiPath`admin/git-host-connections`;
    case 'team':
      return apiPath`teams/${owner.name}/git-host-connections`;
    case 'project':
      return apiPath`projects/${owner.name}/git-host-connections`;
  }
}

@Injectable({ providedIn: 'root' })
export class GitHostConnectionsApi {
  private api = inject(ApiService);

  list(owner: GitHostConnectionOwner, repository?: string): Observable<GitHostConnectionSummary[]> {
    return this.api.get<GitHostConnectionSummary[]>(
      appendQueryParams(getOwnerGitHostConnectionsPathPrefix(owner), { repository: repository || undefined }),
    );
  }

  create(owner: GitHostConnectionOwner, body: CreateGitHostConnectionRequest): Observable<GitHostConnectionResponse> {
    return this.api.put<GitHostConnectionResponse>(getOwnerGitHostConnectionsPathPrefix(owner), body);
  }

  get(owner: GitHostConnectionOwner, id: string): Observable<GitHostConnectionResponse> {
    return this.api.get<GitHostConnectionResponse>(apiPath`${getOwnerGitHostConnectionsPathPrefix(owner)}/${id}`);
  }

  patch(owner: GitHostConnectionOwner, id: string, body: PatchGitHostConnectionRequest): Observable<GitHostConnectionResponse> {
    return this.api.patch<GitHostConnectionResponse>(apiPath`${getOwnerGitHostConnectionsPathPrefix(owner)}/${id}`, body);
  }

  delete(owner: GitHostConnectionOwner, id: string): Observable<boolean> {
    return this.api.delete<boolean>(apiPath`${getOwnerGitHostConnectionsPathPrefix(owner)}/${id}`);
  }

  listDeliveries(owner: GitHostConnectionOwner, id: string): Observable<IncomingWebhookDeliveryResponse[]> {
    return this.api.get<IncomingWebhookDeliveryResponse[]>(apiPath`${getOwnerGitHostConnectionsPathPrefix(owner)}/${id}/deliveries`);
  }

  listTasks(viewer: GitHostConnectionOwner, id: string): Observable<GitHostConnectionTaskResponse[]> {
    return this.api.get<GitHostConnectionTaskResponse[]>(apiPath`${getOwnerGitHostConnectionsPathPrefix(viewer)}/${id}/tasks`);
  }

  test(owner: GitHostConnectionOwner, id: string): Observable<GitHostConnectionTestResponse> {
    return this.api.post<GitHostConnectionTestResponse>(apiPath`${getOwnerGitHostConnectionsPathPrefix(owner)}/${id}/test`);
  }

  listPendingGithubAppInstallations(project: string): Observable<PendingInstallation[]> {
    return this.api.get<PendingInstallation[]>(`projects/${encodeURIComponent(project)}/github-app-installations`);
  }

  approveGitHubAppInstallation(project: string, installationId: number, requireInstaller: boolean): Observable<boolean> {
    return this.api.post<boolean>(
      `projects/${encodeURIComponent(project)}/github-app-installations/${installationId}/approve?require_installer=${requireInstaller}`,
    );
  }

  getGitHostConnectionRepositoryGrants(owner: GitHostConnectionOwner, id: string): Observable<RepositoryGrantResponse[]> {
    return this.api.get<RepositoryGrantResponse[]>(apiPath`${getOwnerGitHostConnectionsPathPrefix(owner)}/${id}/repository-grants`);
  }

  addRepositoryGrantToGitHostConnection(
    owner: GitHostConnectionOwner,
    id: string,
    body: CreateRepositoryGrantRequest,
  ): Observable<RepositoryGrantResponse> {
    return this.api.put<RepositoryGrantResponse>(apiPath`${getOwnerGitHostConnectionsPathPrefix(owner)}/${id}/repository-grants`, body);
  }

  deleteRepositoryGrantOfGitHostConnection(owner: GitHostConnectionOwner, id: string, grantId: string): Observable<boolean> {
    return this.api.delete<boolean>(apiPath`${getOwnerGitHostConnectionsPathPrefix(owner)}/${id}/repository-grants/${grantId}`);
  }
}
