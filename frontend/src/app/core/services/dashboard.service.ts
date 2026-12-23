/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { asSectionRequest } from '@core/interceptors/request-context';
import { ApiService } from './api.service';
import { apiPath, appendQueryParams } from './api-path';
import { Activity, DashboardStats, Filter, TasksPage, Rail } from '@core/models';

@Injectable({ providedIn: 'root' })
export class DashboardService {
  private api = inject(ApiService);

  stats(): Observable<DashboardStats> {
    return this.api.get<DashboardStats>(apiPath`dashboard/stats`, asSectionRequest());
  }

  tasks(filter: Filter | null, page: number, perPage: number, history: number): Observable<TasksPage> {
    return this.api.get<TasksPage>(
      appendQueryParams(apiPath`dashboard/tasks`, { filter, page, per_page: perPage, history }),
      asSectionRequest(),
    );
  }

  activity(): Observable<Activity> {
    return this.api.get<Activity>(apiPath`dashboard/activity?tz_offset_minutes=${-new Date().getTimezoneOffset()}`, asSectionRequest());
  }

  rail(): Observable<Rail> {
    return this.api.get<Rail>(apiPath`dashboard/rail`, asSectionRequest());
  }
}
