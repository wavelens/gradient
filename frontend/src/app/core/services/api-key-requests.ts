/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Observable } from 'rxjs';
import { ApiService } from './api.service';
import { ApiPath, apiPath } from './api-path';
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
  reach?(key: ApiKeyInfo): Observable<ApiKeyVisibleProjectsAndCachesWithPermissionsResponse>;
  delete(key: Pick<ApiKeyInfo, 'id' | 'name'>): Observable<string>;
  revoke(id: string): Observable<string>;
  regenerate(id: string): Observable<string>;
}

const userKeysPath = apiPath`user/keys`;

function sharedRequests(api: ApiService, basePath: ApiPath): Pick<ApiKeyRequests, 'list' | 'create' | 'update' | 'revoke' | 'regenerate'> {
  return {
    list: () => api.get<ApiKeyInfo[]>(basePath),
    create: (body) => api.post<string>(basePath, body),
    update: (id, body) => api.patch<ApiKeyInfo>(apiPath`${basePath}/${id}`, body),
    revoke: (id) => api.post<string>(apiPath`${basePath}/${id}/revoke`, {}),
    regenerate: (id) => api.post<string>(apiPath`${basePath}/${id}/regenerate`, {}),
  };
}

export function createUserApiKeyRequests(api: ApiService): ApiKeyRequests {
  return {
    ...sharedRequests(api, userKeysPath),
    permissions: () => api.get<ApiKeyPermissionsResponse>(apiPath`${userKeysPath}/permissions`),
    reach: (key) => api.get<ApiKeyVisibleProjectsAndCachesWithPermissionsResponse>(apiPath`${userKeysPath}/${key.id}/reach`),
    delete: (key) => api.delete<string>(userKeysPath, { name: key.name }),
  };
}

export function createApiKeyRequests(api: ApiService, basePath: ApiPath): ApiKeyRequests {
  return {
    ...sharedRequests(api, basePath),
    permissions: () => api.get<ApiKeyPermissionsResponse>(apiPath`${userKeysPath}/permissions`),
    delete: (key) => api.delete<string>(apiPath`${basePath}/${key.id}`),
  };
}
