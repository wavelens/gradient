/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Observable } from 'rxjs';
import { ApiService } from './api.service';
import { CreateProjectSshKeyRequest, ProjectSshKey, SshKeyInfo } from '@core/models';

export type SshKeyListRow = SshKeyInfo & Partial<Pick<ProjectSshKey, 'permissions'>>;
export type AddSshKeyRequest = Pick<CreateProjectSshKeyRequest, 'name' | 'public_key'> & Partial<Pick<CreateProjectSshKeyRequest, 'permissions'>>;

export interface SshKeyRequests {
  list(): Observable<SshKeyListRow[]>;
  add(body: AddSshKeyRequest): Observable<SshKeyListRow>;
  delete(id: string): Observable<string>;
}

export function createSshKeyRequests(api: ApiService, basePath: string): SshKeyRequests {
  return {
    list: () => api.get<SshKeyListRow[]>(basePath),
    add: (body) => api.post<SshKeyListRow>(basePath, body),
    delete: (id) => api.delete<string>(`${basePath}/${id}`),
  };
}
