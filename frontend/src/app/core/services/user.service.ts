/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { ApiService } from './api.service';
import { ApiKeyRequests, createApiClient } from './api-key-requests';
import {
  GetUserSettingsResponse,
  SshKeyInfo,
  SessionInfo,
  Paginated,
  AuditLogEntry,
  PendingUserDecisionsResponse,
  PatchUserSettingsRequest,
  DeleteUserRequest,
  UserSearchResult,
  UserAccessSummary,
} from '@core/models';

@Injectable({ providedIn: 'root' })
export class UserService {
  private api = inject(ApiService);
  readonly apiKeys: ApiKeyRequests = createApiClient(this.api, 'user/keys');

  getUserSettings(): Observable<GetUserSettingsResponse> {
    return this.api.get<GetUserSettingsResponse>('user/settings');
  }

  updateUserSettings(data: PatchUserSettingsRequest): Observable<string> {
    return this.api.patch<string>('user/settings', data);
  }

  deleteUser(confirmation: DeleteUserRequest): Observable<string> {
    return this.api.delete<string>('user', confirmation);
  }

  disconnectLoginProvider(id: string): Observable<string> {
    return this.api.delete<string>(`user/identities/${encodeURIComponent(id)}`);
  }

  getSshKeys(): Observable<SshKeyInfo[]> {
    return this.api.get<SshKeyInfo[]>('user/ssh-keys');
  }

  addSshKey(name: string, publicKey: string): Observable<SshKeyInfo> {
    return this.api.post<SshKeyInfo>('user/ssh-keys', { name, public_key: publicKey });
  }

  deleteSshKey(id: string): Observable<string> {
    return this.api.delete<string>(`user/ssh-keys/${id}`);
  }

  getRequestsAwaitingUserDecision(): Observable<PendingUserDecisionsResponse> {
    return this.api.get<PendingUserDecisionsResponse>('user/requests');
  }

  acceptInvite(token: string): Observable<string> {
    return this.api.post<string>('user/invites/accept', { token });
  }

  declineInvite(token: string): Observable<string> {
    return this.api.post<string>('user/invites/decline', { token });
  }

  getSessions(page = 1, perPage = 50): Observable<Paginated<SessionInfo[]>> {
    return this.api.get<Paginated<SessionInfo[]>>(`user/sessions?page=${page}&per_page=${perPage}`);
  }

  revokeSession(id: string): Observable<string> {
    return this.api.delete<string>(`user/sessions/${id}`);
  }

  getAuditLog(page = 1, perPage = 50): Observable<Paginated<AuditLogEntry[]>> {
    return this.api.get<Paginated<AuditLogEntry[]>>(
      `user/audit-log?page=${page}&per_page=${perPage}`,
    );
  }

  searchUsers(query: string): Observable<UserSearchResult[]> {
    return this.api.get<UserSearchResult[]>(`user/search?q=${encodeURIComponent(query)}`);
  }

  getProjectsCachesAndTeamsCurrentUserCanReach(): Observable<UserAccessSummary> {
    return this.api.get<UserAccessSummary>('user/access');
  }
}
