/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { ApiService } from './api.service';
import { apiPath } from './api-path';
import { AddNixChannelRequest, PatchProjectNixChannelRequest, ProjectNixChannelSummary } from '@core/models';

@Injectable({ providedIn: 'root' })
export class ProjectNixChannelService {
  private api = inject(ApiService);

  list(project: string): Observable<ProjectNixChannelSummary[]> {
    return this.api.get<ProjectNixChannelSummary[]>(apiPath`projects/${project}/nix-channels`);
  }

  create(project: string, name: string, url: string): Observable<ProjectNixChannelSummary> {
    const body: AddNixChannelRequest = { name, url };
    return this.api.post<ProjectNixChannelSummary>(apiPath`projects/${project}/nix-channels`, body);
  }

  updateChannelUrlByName(project: string, name: string, url: string): Observable<ProjectNixChannelSummary> {
    const body: PatchProjectNixChannelRequest = { url };
    return this.api.patch<ProjectNixChannelSummary>(apiPath`projects/${project}/nix-channels/${name}`, body);
  }

  remove(project: string, name: string): Observable<boolean> {
    return this.api.delete<boolean>(apiPath`projects/${project}/nix-channels/${name}`);
  }
}
