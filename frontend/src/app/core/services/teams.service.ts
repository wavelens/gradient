/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { ApiService } from './api.service';
import { apiPath } from './api-path';
import {
  TeamSummary,
  CreatedEntityResponse,
  TeamResponse,
  PatchTeamRequest,
  TeamMemberItem,
  TeamRole,
  PendingInvitationItem,
  TeamWorkerEntry,
  RegisterWorkerRequest,
  PatchWorkerRequest,
  TeamGrants,
  TeamRequestItem,
  TeamGrantEntry,
  GrantProjectRequest,
  WorkerRegistrationResponse,
  PatchProjectGrantRequest,
  TeamGrantPickerRow,
  AddTeamMemberRequest,
} from '@core/models';

@Injectable({ providedIn: 'root' })
export class TeamsService {
  private api = inject(ApiService);

  list(): Observable<TeamSummary[]> {
    return this.api.get<TeamSummary[]>(apiPath`teams`);
  }

  checkTeamNameAvailable(name: string): Observable<boolean> {
    return this.api.get<boolean>(apiPath`team-name-available?name=${name}`);
  }

  create(name: string, displayName: string): Observable<CreatedEntityResponse> {
    return this.api.put<CreatedEntityResponse>(apiPath`teams`, { name, display_name: displayName });
  }

  get(team: string): Observable<TeamResponse> {
    return this.api.get<TeamResponse>(apiPath`teams/${team}`);
  }

  update(team: string, patch: PatchTeamRequest): Observable<string> {
    return this.api.patch<string>(apiPath`teams/${team}`, patch);
  }

  remove(team: string): Observable<string> {
    return this.api.delete<string>(apiPath`teams/${team}`);
  }

  members(team: string): Observable<TeamMemberItem[]> {
    return this.api.get<TeamMemberItem[]>(apiPath`teams/${team}/members`);
  }

  listAllTeamsWithCountsForGrantTeamPicker(): Observable<TeamGrantPickerRow[]> {
    return this.api.get<TeamGrantPickerRow[]>(apiPath`all-teams`);
  }

  addMember(team: string, user: string, role: TeamRole, addNow: boolean): Observable<string> {
    const request: AddTeamMemberRequest = { user, role, add_as_member_immediately: addNow };
    return this.api.post<string>(apiPath`teams/${team}/members`, request);
  }

  updateMember(team: string, user: string, role: TeamRole): Observable<string> {
    return this.api.patch<string>(apiPath`teams/${team}/members`, { user, role });
  }

  removeMember(team: string, user: string): Observable<string> {
    return this.api.delete<string>(apiPath`teams/${team}/members`, { user });
  }

  removeOwnMembership(team: string): Observable<string> {
    return this.api.delete<string>(apiPath`teams/${team}/members/me`);
  }

  invitations(team: string): Observable<PendingInvitationItem[]> {
    return this.api.get<PendingInvitationItem[]>(apiPath`teams/${team}/invitations`);
  }

  revokeInvitation(team: string, user: string): Observable<string> {
    return this.api.delete<string>(apiPath`teams/${team}/invitations`, { user });
  }

  workers(team: string): Observable<TeamWorkerEntry[]> {
    return this.api.get<TeamWorkerEntry[]>(apiPath`teams/${team}/workers`);
  }

  registerWorker(team: string, worker: RegisterWorkerRequest): Observable<WorkerRegistrationResponse> {
    return this.api.post<WorkerRegistrationResponse>(apiPath`teams/${team}/workers`, worker);
  }

  updateWorker(team: string, workerId: string, patch: PatchWorkerRequest): Observable<string> {
    return this.api.patch<string>(apiPath`teams/${team}/workers/${workerId}`, patch);
  }

  removeWorker(team: string, workerId: string): Observable<string> {
    return this.api.delete<string>(apiPath`teams/${team}/workers/${workerId}`);
  }

  grants(team: string): Observable<TeamGrants> {
    return this.api.get<TeamGrants>(apiPath`teams/${team}/grants`);
  }

  requests(team: string): Observable<TeamRequestItem[]> {
    return this.api.get<TeamRequestItem[]>(apiPath`teams/${team}/requests`);
  }

  approveRequest(team: string, id: string): Observable<string> {
    return this.api.post<string>(apiPath`teams/${team}/requests/${id}`, {});
  }

  denyRequest(team: string, id: string): Observable<string> {
    return this.api.delete<string>(apiPath`teams/${team}/requests/${id}`);
  }

  projectGrants(project: string): Observable<TeamGrantEntry[]> {
    return this.api.get<TeamGrantEntry[]>(apiPath`projects/${project}/teams`);
  }

  grantProject(project: string, grant: GrantProjectRequest): Observable<string> {
    return this.api.post<string>(apiPath`projects/${project}/teams`, grant);
  }

  updateProjectGrant(project: string, team: string, patch: PatchProjectGrantRequest): Observable<string> {
    return this.api.patch<string>(apiPath`projects/${project}/teams/${team}`, patch);
  }

  removeProjectGrant(project: string, team: string): Observable<string> {
    return this.api.delete<string>(apiPath`projects/${project}/teams/${team}`);
  }

  cacheGrants(cache: string): Observable<TeamGrantEntry[]> {
    return this.api.get<TeamGrantEntry[]>(apiPath`caches/${cache}/teams`);
  }

  grantCache(cache: string, team: string, role: string): Observable<string> {
    return this.api.post<string>(apiPath`caches/${cache}/teams`, { team, role });
  }

  updateCacheGrant(cache: string, team: string, role: string): Observable<string> {
    return this.api.patch<string>(apiPath`caches/${cache}/teams/${team}`, { role });
  }

  removeCacheGrant(cache: string, team: string): Observable<string> {
    return this.api.delete<string>(apiPath`caches/${cache}/teams/${team}`);
  }
}
