/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { ApiService } from './api.service';
import { ApiPath, apiPath } from './api-path';
import {
  DeletedResponse,
  FireOutcome,
  TriggerOut,
  CreateTriggerRequest,
  UpdateTriggerRequest,
  TriggerConfig,
} from '@core/models';

@Injectable({ providedIn: 'root' })
export class TriggersService {
  private api = inject(ApiService);

  private base(project: string, proj: string): ApiPath {
    return apiPath`tasks/${project}/${proj}/triggers`;
  }

  list(project: string, proj: string): Observable<TriggerOut[]> {
    return this.api.get<TriggerOut[]>(this.base(project, proj));
  }

  create(project: string, proj: string, body: CreateTriggerRequest): Observable<TriggerOut> {
    return this.api.post<TriggerOut>(this.base(project, proj), body);
  }

  get(project: string, proj: string, id: string): Observable<TriggerOut> {
    return this.api.get<TriggerOut>(apiPath`${this.base(project, proj)}/${id}`);
  }

  update(project: string, proj: string, id: string, body: UpdateTriggerRequest): Observable<TriggerOut> {
    return this.api.patch<TriggerOut>(apiPath`${this.base(project, proj)}/${id}`, body);
  }

  delete(project: string, proj: string, id: string): Observable<DeletedResponse> {
    return this.api.delete<DeletedResponse>(apiPath`${this.base(project, proj)}/${id}`);
  }

  fireNow(project: string, proj: string, id: string): Observable<FireOutcome> {
    return this.api.post<FireOutcome>(apiPath`${this.base(project, proj)}/${id}/test`);
  }

  replacePostRequestTriggerSecret(project: string, proj: string, id: string): Observable<TriggerOut> {
    return this.api.post<TriggerOut>(apiPath`${this.base(project, proj)}/${id}/secret`);
  }

  getSuggestedPushAndPullRequestTriggerConfigs(project: string, repository: string): Observable<TriggerConfig[]> {
    return this.api.get<TriggerConfig[]>(apiPath`projects/${project}/trigger-suggestions?repository=${repository}`);
  }

  setDefault(project: string, proj: string, id: string): Observable<TriggerOut> {
    return this.api.post<TriggerOut>(apiPath`${this.base(project, proj)}/${id}/default`);
  }
}
