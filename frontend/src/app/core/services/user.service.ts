/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { ApiService } from './api.service';
import { apiPath } from './api-path';
import { ApiKeyRequests, createUserApiKeyRequests } from './api-key-requests';
import { SshKeyRequests, createSshKeyRequests } from './ssh-key-requests';
import {
  GetUserSettingsResponse,
  SessionInfo,
  Paginated,
  AuditLogEntry,
  PendingUserDecisionsResponse,
  PatchUserSettingsRequest,
  ChangeUserPasswordRequest,
  DeleteUserRequest,
  UserSearchResult,
  UserAccessSummary,
} from '@core/models';

@Injectable({ providedIn: 'root' })
export class UserService {
  private api = inject(ApiService);
  readonly apiKeys: ApiKeyRequests = createUserApiKeyRequests(this.api);
  readonly sshKeys: SshKeyRequests = createSshKeyRequests(this.api, apiPath`user/ssh-keys`);

  getUserSettings(): Observable<GetUserSettingsResponse> {
    return this.api.get<GetUserSettingsResponse>(apiPath`user/settings`);
  }

  updateUserSettings(data: PatchUserSettingsRequest): Observable<string> {
    return this.api.patch<string>(apiPath`user/settings`, data);
  }

  changePassword(data: ChangeUserPasswordRequest): Observable<string> {
    return this.api.put<string>(apiPath`user/password`, data);
  }

  deleteUser(confirmation: DeleteUserRequest): Observable<string> {
    return this.api.delete<string>(apiPath`user`, confirmation);
  }

  disconnectLoginProvider(id: string): Observable<string> {
    return this.api.delete<string>(apiPath`user/identities/${id}`);
  }

  getRequestsAwaitingUserDecision(): Observable<PendingUserDecisionsResponse> {
    return this.api.get<PendingUserDecisionsResponse>(apiPath`user/requests`);
  }

  acceptInvite(token: string): Observable<string> {
    return this.api.post<string>(apiPath`user/invites/accept`, { token });
  }

  declineInvite(token: string): Observable<string> {
    return this.api.post<string>(apiPath`user/invites/decline`, { token });
  }

  getSessions(page = 1, perPage = 50): Observable<Paginated<SessionInfo[]>> {
    return this.api.get<Paginated<SessionInfo[]>>(apiPath`user/sessions?page=${page}&per_page=${perPage}`);
  }

  revokeSession(id: string): Observable<string> {
    return this.api.delete<string>(apiPath`user/sessions/${id}`);
  }

  getAuditLog(page = 1, perPage = 50): Observable<Paginated<AuditLogEntry[]>> {
    return this.api.get<Paginated<AuditLogEntry[]>>(
      apiPath`user/audit-log?page=${page}&per_page=${perPage}`,
    );
  }

  searchUsers(query: string): Observable<UserSearchResult[]> {
    return this.api.get<UserSearchResult[]>(apiPath`user/search?q=${query}`);
  }

  getProjectsCachesAndTeamsCurrentUserCanReach(): Observable<UserAccessSummary> {
    return this.api.get<UserAccessSummary>(apiPath`user/access`);
  }
}
