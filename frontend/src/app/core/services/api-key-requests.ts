/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Observable } from 'rxjs';
import { ApiService } from './api.service';
import {
  ApiKeyInfo,
  ApiKeyPermissionsResponse,
  ApiKeyVisibleProjectsAndCachesWithPermissionsResponse,
  CreateApiKeyRequest,
  PatchApiKeyRequest,
} from '@core/models';

export interface ApiKeyRequests {
  list(): Observable<ApiKeyInfo[]>;
  create(body: CreateApiKeyRequest): Observable<string>;
  update(id: string, body: PatchApiKeyRequest): Observable<ApiKeyInfo>;
  permissions(): Observable<ApiKeyPermissionsResponse>;
  reach(id: string): Observable<ApiKeyVisibleProjectsAndCachesWithPermissionsResponse>;
  delete(name: string): Observable<string>;
  revoke(id: string): Observable<string>;
  regenerate(id: string): Observable<string>;
}

export function createApiClient(api: ApiService, basePath: string): ApiKeyRequests {
  return {
    list: () => api.get<ApiKeyInfo[]>(basePath),
    create: (body) => api.post<string>(basePath, body),
    update: (id, body) => api.patch<ApiKeyInfo>(`${basePath}/${id}`, body),
    permissions: () => api.get<ApiKeyPermissionsResponse>(`${basePath}/permissions`),
    reach: (id) => api.get<ApiKeyVisibleProjectsAndCachesWithPermissionsResponse>(`${basePath}/${id}/reach`),
    delete: (name) => api.delete<string>(basePath, { name }),
    revoke: (id) => api.post<string>(`${basePath}/${id}/revoke`, {}),
    regenerate: (id) => api.post<string>(`${basePath}/${id}/regenerate`, {}),
  };
}
