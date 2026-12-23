/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { ApiService } from '@core/services/api.service';
import { apiPath } from './api-path';
import {
  AdminStorageResponse,
  AdminWorkerListEntry,
  DrainingResponse,
  EffectiveConfigOption,
  GithubAppManifestResponse,
  ManifestResult,
  StartDeepGcResponse,
  AdminTaskDto,
  RevokedUserAccessCounts,
  UserAccessSummary,
} from '@core/models';

@Injectable({ providedIn: 'root' })
export class AdminService {
  private api = inject(ApiService);

  requestGithubAppManifest(organization?: string): Observable<GithubAppManifestResponse> {
    return this.api.post<GithubAppManifestResponse>(apiPath`admin/github-app/manifest`, { organization });
  }

  fetchGithubAppCredentials(): Observable<ManifestResult> {
    return this.api.post<ManifestResult>(apiPath`admin/github-app/credentials`, {});
  }

  startDeepGc(): Observable<StartDeepGcResponse> {
    return this.api.post<StartDeepGcResponse>(apiPath`admin/maintenance/deep-gc`, {});
  }

  setDraining(enabled: boolean): Observable<DrainingResponse> {
    return this.api.post<DrainingResponse>(apiPath`admin/draining`, { enabled });
  }

  listTasks(): Observable<AdminTaskDto[]> {
    return this.api.get<AdminTaskDto[]>(apiPath`admin/tasks`);
  }

  getUserAccessToAllProjectsCachesAndTeams(user: string): Observable<UserAccessSummary> {
    return this.api.get<UserAccessSummary>(apiPath`users/${user}/access`);
  }

  setUserActive(user: string, active: boolean): Observable<UserAccessSummary> {
    return this.api.patch<UserAccessSummary>(`users/${encodeURIComponent(user)}`, { active });
  }

  removeUserMembershipsAndInvitationsAndReturnCounts(user: string): Observable<RevokedUserAccessCounts> {
    return this.api.post<RevokedUserAccessCounts>(apiPath`users/${user}/revoke-access`, {});
  }

  listWorkers(): Observable<AdminWorkerListEntry[]> {
    return this.api.get<AdminWorkerListEntry[]>(apiPath`admin/workers`);
  }

  setWorkerDraining(worker: string, draining: boolean): Observable<AdminWorkerListEntry> {
    return this.api.patch<AdminWorkerListEntry>(apiPath`admin/workers/${worker}`, { draining });
  }

  setAllWorkersDraining(draining: boolean): Observable<AdminWorkerListEntry[]> {
    return this.api.patch<AdminWorkerListEntry[]>(apiPath`admin/workers`, { draining });
  }

  getDiskAndStorageUsageByCacheProjectAndTask(): Observable<AdminStorageResponse> {
    return this.api.get<AdminStorageResponse>(apiPath`admin/storage`);
  }

  startGcRound(): Observable<void> {
    return this.api.post<void>(apiPath`admin/maintenance/gc`, {});
  }

  getServerOptionsWithValuesAndSources(): Observable<EffectiveConfigOption[]> {
    return this.api.get<EffectiveConfigOption[]>(apiPath`admin/config`);
  }
}
