/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { EMPTY, Observable, expand, map, reduce } from 'rxjs';
import { ApiService } from './api.service';
import { apiPath, appendQueryParams } from './api-path';
import {
  Paginated,
  RoleListResponse_ProjectRoleOwner,
  RoleResponse_ProjectRoleOwner,
  ProjectSummary,
  PendingInvitationItem,
  CacheSubscriptionItem,
  CacheSubscriptionMode,
  TaskChannelSummary,
  SubscribableCache,
  ProjectResponse,
  MakeProjectRequest,
  GitHttpsCredentialResponse,
  GitSshHostKeyResponse,
  SaveGitHttpsCredentialRequestBody,
  SaveHostKeyRequestBody,
  ScannedHostKey,
  PatchProjectRequest,
  CreateRoleRequest,
  PatchRoleRequest,
  PublicProjectSummary,
  CreateProjectResponse,
  PersonWithAccessToProjectOrCache,
  KeyOrWorkerWithAccessToProjectOrCache,
  AddMemberRequest,
  ProjectReadinessResponse,
} from '@core/models';
import { asSectionRequest } from '@core/interceptors/request-context';
import { ApiKeyRequests, createApiKeyRequests } from './api-key-requests';
import { SshKeyRequests, createSshKeyRequests } from './ssh-key-requests';

@Injectable({ providedIn: 'root' })
export class ProjectsService {
  private api = inject(ApiService);

  getProjects(page = 1, perPage = 50): Observable<Paginated<ProjectSummary[]>> {
    return this.api.get<Paginated<ProjectSummary[]>>(apiPath`projects?page=${page}&per_page=${perPage}`);
  }

  getAllProjects(): Observable<ProjectSummary[]> {
    const perPage = 100;
    return this.getProjects(1, perPage).pipe(
      expand((paginated) => (paginated.page * perPage < paginated.total ? this.getProjects(paginated.page + 1, perPage) : EMPTY)),
      map((paginated) => paginated.items),
      reduce((all, items) => [...all, ...items], [] as ProjectSummary[]),
    );
  }

  getPublicProjects(page = 1, perPage = 50): Observable<Paginated<PublicProjectSummary[]>> {
    return this.api.get<Paginated<PublicProjectSummary[]>>(apiPath`public-projects?page=${page}&per_page=${perPage}`);
  }

  setPublic(name: string): Observable<string> {
    return this.api.post<string>(apiPath`projects/${name}/public`);
  }

  setPrivate(name: string): Observable<string> {
    return this.api.delete<string>(apiPath`projects/${name}/public`);
  }

  getProject(name: string): Observable<ProjectResponse> {
    return this.api.get<ProjectResponse>(apiPath`projects/${name}`);
  }

  createProject(data: MakeProjectRequest): Observable<CreateProjectResponse> {
    return this.api.put<CreateProjectResponse>(apiPath`projects`, data);
  }

  updateProject(
    name: string,
    data: PatchProjectRequest
  ): Observable<string> {
    return this.api.patch<string>(apiPath`projects/${name}`, data);
  }

  deleteProject(name: string, publishedSbomCount: number): Observable<string> {
    return this.api.delete<string>(appendQueryParams(apiPath`projects/${name}`, { delete_published_sboms: publishedSbomCount || undefined }));
  }

  getAccess(project: string): Observable<PersonWithAccessToProjectOrCache[]> {
    return this.api.get<PersonWithAccessToProjectOrCache[]>(apiPath`projects/${project}/access`);
  }

  addMember(project: string, user: string, role: string, addNow: boolean): Observable<string> {
    const request: AddMemberRequest = { user, role, add_as_member_immediately: addNow };
    return this.api.post<string>(apiPath`projects/${project}/users`, request);
  }

  updateMemberRole(project: string, user: string, role: string): Observable<string> {
    return this.api.patch<string>(apiPath`projects/${project}/users`, { user, role });
  }

  removeMember(project: string, user: string): Observable<string> {
    return this.api.delete<string>(apiPath`projects/${project}/users`, { user });
  }

  removeOwnMembership(project: string): Observable<string> {
    return this.api.delete<string>(apiPath`projects/${project}/users/me`);
  }

  keysAndWorkers(project: string): Observable<KeyOrWorkerWithAccessToProjectOrCache[]> {
    return this.api.get<KeyOrWorkerWithAccessToProjectOrCache[]>(apiPath`projects/${project}/access/keys-and-workers`);
  }

  getInvitations(project: string): Observable<PendingInvitationItem[]> {
    return this.api.get<PendingInvitationItem[]>(apiPath`projects/${project}/invitations`);
  }

  revokeInvitation(project: string, user: string): Observable<string> {
    return this.api.delete<string>(apiPath`projects/${project}/invitations`, { user });
  }

  getRoles(project: string): Observable<RoleListResponse_ProjectRoleOwner> {
    return this.api.get<RoleListResponse_ProjectRoleOwner>(apiPath`projects/${project}/roles`);
  }

  createRole(
    project: string,
    data: CreateRoleRequest
  ): Observable<RoleResponse_ProjectRoleOwner> {
    return this.api.post<RoleResponse_ProjectRoleOwner>(apiPath`projects/${project}/roles`, data);
  }

  updateRole(
    project: string,
    roleId: string,
    data: PatchRoleRequest
  ): Observable<RoleResponse_ProjectRoleOwner> {
    return this.api.patch<RoleResponse_ProjectRoleOwner>(apiPath`projects/${project}/roles/${roleId}`, data);
  }

  deleteRole(project: string, roleId: string): Observable<boolean> {
    return this.api.delete<boolean>(apiPath`projects/${project}/roles/${roleId}`);
  }

  getSSHKey(project: string): Observable<string> {
    return this.api.get<string>(apiPath`projects/${project}/ssh`);
  }

  generateSSHKey(project: string): Observable<string> {
    return this.api.post<string>(apiPath`projects/${project}/ssh`);
  }

  listSSHHostKeys(project: string): Observable<GitSshHostKeyResponse[]> {
    return this.api.get<GitSshHostKeyResponse[]>(apiPath`projects/${project}/ssh/host-keys`);
  }

  scanSavedHostKey(project: string, id: string): Observable<ScannedHostKey> {
    return this.api.post<ScannedHostKey>(apiPath`projects/${project}/ssh/host-keys/${id}/scan`);
  }

  saveHostKey(project: string, body: SaveHostKeyRequestBody): Observable<GitSshHostKeyResponse> {
    return this.api.put<GitSshHostKeyResponse>(apiPath`projects/${project}/ssh/host-keys`, body);
  }

  deleteSavedHostKey(project: string, id: string): Observable<boolean> {
    return this.api.delete<boolean>(apiPath`projects/${project}/ssh/host-keys/${id}`);
  }

  listSavedHTTPSGitCredentials(project: string): Observable<GitHttpsCredentialResponse[]> {
    return this.api.get<GitHttpsCredentialResponse[]>(apiPath`projects/${project}/git/https-credentials`);
  }

  saveHttpsGitCredential(project: string, body: SaveGitHttpsCredentialRequestBody): Observable<GitHttpsCredentialResponse> {
    return this.api.put<GitHttpsCredentialResponse>(apiPath`projects/${project}/git/https-credentials`, body);
  }

  deleteSavedHttpsGitCredential(project: string, id: string): Observable<boolean> {
    return this.api.delete<boolean>(apiPath`projects/${project}/git/https-credentials/${id}`);
  }

  checkProjectNameAvailable(name: string): Observable<boolean> {
    return this.api.get<boolean>(apiPath`project-name-available?name=${name}`);
  }

  getProjectReadiness(project: string): Observable<ProjectReadinessResponse> {
    return this.api.get<ProjectReadinessResponse>(apiPath`projects/${project}/readiness`, asSectionRequest());
  }

  listPublishedChannels(project: string): Observable<TaskChannelSummary[]> {
    return this.api.get<TaskChannelSummary[]>(apiPath`projects/${project}/published-channels`, asSectionRequest());
  }

  getApiKeyRequests(project: string): ApiKeyRequests {
    return createApiKeyRequests(this.api, apiPath`projects/${project}/api-keys`);
  }

  getSshKeyRequests(project: string): SshKeyRequests {
    return createSshKeyRequests(this.api, apiPath`projects/${project}/ssh-keys`);
  }

  getSubscribedCaches(project: string): Observable<CacheSubscriptionItem[]> {
    return this.api.get<CacheSubscriptionItem[]>(apiPath`projects/${project}/subscribe`);
  }

  getSubscribableCaches(project: string): Observable<SubscribableCache[]> {
    return this.api.get<SubscribableCache[]>(apiPath`projects/${project}/subscribable-caches`);
  }

  subscribeCache(project: string, cache: string, mode?: CacheSubscriptionMode): Observable<string> {
    return this.api.post<string>(apiPath`projects/${project}/subscribe/${cache}`, mode ? { mode } : {});
  }

  setCacheSubscriptionSignOutputs(project: string, cache: string, signOutputs: boolean): Observable<string> {
    return this.api.patch<string>(apiPath`projects/${project}/subscribe/${cache}`, { sign_outputs: signOutputs });
  }

  unsubscribeCache(project: string, cache: string): Observable<string> {
    return this.api.delete<string>(apiPath`projects/${project}/subscribe/${cache}`);
  }
}
