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
  AddRepositoryRequest,
  PatchProjectRepositoryGitHostRequest,
  ProjectTaskRepositorySummary,
  SyncOutcome,
} from '@core/models';

@Injectable({ providedIn: 'root' })
export class ProjectGitRepositoryService {
  private api = inject(ApiService);

  list(project: string): Observable<ProjectTaskRepositorySummary[]> {
    return this.api.get<ProjectTaskRepositorySummary[]>(apiPath`projects/${project}/task-repositories`);
  }

  add(project: string, repository: string, connection: string | null): Observable<ProjectTaskRepositorySummary> {
    const body: AddRepositoryRequest = { repository, git_host_connection: connection };
    return this.api.post<ProjectTaskRepositorySummary>(apiPath`projects/${project}/task-repositories`, body);
  }

  setGitRepoHostConnection(project: string, id: string, connection: string | null): Observable<ProjectTaskRepositorySummary> {
    const body: PatchProjectRepositoryGitHostRequest = { git_host_connection: connection };
    return this.api.patch<ProjectTaskRepositorySummary>(apiPath`projects/${project}/task-repositories/${id}`, body);
  }

  syncTasks(project: string, id: string): Observable<SyncOutcome> {
    return this.api.post<SyncOutcome>(apiPath`projects/${project}/task-repositories/${id}/sync`, {});
  }

  remove(project: string, id: string): Observable<boolean> {
    return this.api.delete<boolean>(apiPath`projects/${project}/task-repositories/${id}`);
  }
}
