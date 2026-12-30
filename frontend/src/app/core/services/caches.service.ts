/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { EMPTY, Observable, expand, map, reduce, tap } from 'rxjs';
import { ApiService } from './api.service';
import { apiPath, appendQueryParams } from './api-path';
import { AuthService } from './auth.service';
import { ApiKeyRequests, createApiKeyRequests } from './api-key-requests';
import {
  CachePublicKeyHistory,
  Paginated,
  RoleListResponse_CacheRoleOwner,
  RoleResponse_CacheRoleOwner,
  Cache,
  CreatedEntityResponse,
  CacheStatsResponse,
  TrafficKind,
  UpstreamCacheItem,
  UpstreamTestResponse,
  GradientCacheResponse,
  NarSummary,
  NarDetail,
  CachedPathPinStateChangeCount,
  NarStats,
  PendingInvitationItem,
  SubscriptionRequestItem,
  CacheSubscriptionMode,
  CacheSubscribersResponse,
  MakeCacheRequest,
  PatchCacheRequest,
  CacheResponse,
  AddUpstreamRequest,
  PatchUpstreamRequest,
  CreateRoleRequest,
  PatchRoleRequest,
  PersonWithAccessToProjectOrCache,
  KeyOrWorkerWithAccessToProjectOrCache,
  AddMemberRequest,
} from '@core/models';

export interface NarListQuery {
  hash?: string;
  package?: string;
  sort?: string;
  order?: string;
  pinned?: boolean;
  page?: number;
  per_page?: number;
}

@Injectable({ providedIn: 'root' })
export class CachesService {
  private api = inject(ApiService);
  private auth = inject(AuthService);

  checkCacheNameAvailable(name: string): Observable<boolean> {
    return this.api.get<boolean>(apiPath`cache-name-available?name=${name}`);
  }

  getCaches(page = 1, perPage = 50): Observable<Paginated<Cache[]>> {
    return this.api.get<Paginated<Cache[]>>(apiPath`caches?page=${page}&per_page=${perPage}`);
  }

  getAllCaches(): Observable<Cache[]> {
    const perPage = 100;
    return this.getCaches(1, perPage).pipe(
      expand((paginated) => (paginated.page * perPage < paginated.total ? this.getCaches(paginated.page + 1, perPage) : EMPTY)),
      map((paginated) => paginated.items),
      reduce((all, items) => [...all, ...items], [] as Cache[]),
    );
  }

  getCache(cache: string): Observable<CacheResponse> {
    return this.api.get<CacheResponse>(apiPath`caches/${cache}`);
  }

  getPublicCaches(): Observable<Cache[]> {
    return this.api.get<Cache[]>(apiPath`public-caches`);
  }

  createCache(data: MakeCacheRequest): Observable<CreatedEntityResponse> {
    return this.api.put<CreatedEntityResponse>(apiPath`caches`, data).pipe(tap(() => this.auth.reloadUser()));
  }

  setCachePublic(cache: string): Observable<string> {
    return this.api.post<string>(apiPath`caches/${cache}/public`);
  }

  setCachePrivate(cache: string): Observable<string> {
    return this.api.delete<string>(apiPath`caches/${cache}/public`);
  }

  updateCache(cache: string, data: PatchCacheRequest): Observable<string> {
    return this.api.patch<string>(apiPath`caches/${cache}`, data);
  }

  rotateCacheKeyAndReturnNewPublicKey(cache: string): Observable<string> {
    return this.api.post<string>(apiPath`caches/${cache}/key/rotate`);
  }

  getPublicKeysWithDates(cache: string): Observable<CachePublicKeyHistory> {
    return this.api.get<CachePublicKeyHistory>(apiPath`caches/${cache}/keys`);
  }

  deleteCache(cache: string): Observable<void> {
    return this.api.delete<void>(apiPath`caches/${cache}`).pipe(tap(() => this.auth.reloadUser()));
  }

  activateCache(cache: string): Observable<void> {
    return this.api.post<void>(apiPath`caches/${cache}/active`);
  }

  deactivateCache(cache: string): Observable<void> {
    return this.api.delete<void>(apiPath`caches/${cache}/active`);
  }

  getCacheStats(cache: string, traffic: TrafficKind = 'total'): Observable<CacheStatsResponse> {
    return this.api.get<CacheStatsResponse>(apiPath`caches/${cache}/stats?traffic=${traffic}`);
  }

  getApiKeyRequestsClient(cache: string): ApiKeyRequests {
    return createApiKeyRequests(this.api, apiPath`caches/${cache}/api-keys`);
  }

  getUpstreamCaches(cache: string): Observable<UpstreamCacheItem[]> {
    return this.api.get<UpstreamCacheItem[]>(apiPath`caches/${cache}/upstream-caches`);
  }

  addInternalUpstream(cache: string, data: Omit<Extract<AddUpstreamRequest, { type: 'internal' }>, 'type'>): Observable<string> {
    return this.api.put<string>(apiPath`caches/${cache}/upstream-caches`, { type: 'internal', ...data });
  }

  addGradientProtoUpstream(cache: string, data: Omit<Extract<AddUpstreamRequest, { type: 'gradient_proto' }>, 'type'>): Observable<string> {
    return this.api.put<string>(apiPath`caches/${cache}/upstream-caches`, { type: 'gradient_proto', ...data });
  }

  addHttpUpstream(cache: string, data: Omit<Extract<AddUpstreamRequest, { type: 'http' }>, 'type'>): Observable<string> {
    return this.api.put<string>(apiPath`caches/${cache}/upstream-caches`, { type: 'http', ...data });
  }

  updateUpstream(cache: string, upstreamId: string, data: PatchUpstreamRequest): Observable<string> {
    return this.api.patch<string>(apiPath`caches/${cache}/upstream-caches/${upstreamId}`, data);
  }

  testUpstream(cache: string, upstreamId: string): Observable<UpstreamTestResponse> {
    return this.api.post<UpstreamTestResponse>(apiPath`caches/${cache}/upstream-caches/${upstreamId}/test`, {});
  }

  testGradientUpstream(cache: string, url: string): Observable<GradientCacheResponse> {
    return this.api.post<GradientCacheResponse>(apiPath`caches/${cache}/upstream-caches/gradient-check`, { url });
  }

  removeUpstream(cache: string, upstreamId: string): Observable<void> {
    return this.api.delete<void>(apiPath`caches/${cache}/upstream-caches/${upstreamId}`);
  }

  getCacheNars(cache: string, query: NarListQuery = {}): Observable<Paginated<NarSummary[]>> {
    const filled = Object.fromEntries(Object.entries(query).filter(([, value]) => value !== ''));
    return this.api.get<Paginated<NarSummary[]>>(appendQueryParams(apiPath`caches/${cache}/nars`, filled));
  }

  getCacheNar(cache: string, hash: string): Observable<NarDetail> {
    return this.api.get<NarDetail>(apiPath`caches/${cache}/nars/${hash}`);
  }

  getCacheNarStats(cache: string): Observable<NarStats> {
    return this.api.get<NarStats>(apiPath`caches/${cache}/nars/stats`);
  }

  deleteCacheNar(cache: string, hash: string): Observable<void> {
    return this.api.delete<void>(apiPath`caches/${cache}/nars/${hash}`);
  }

  pinCacheNar(cache: string, hash: string, includeReferencedPaths: boolean): Observable<CachedPathPinStateChangeCount> {
    return this.api.post<CachedPathPinStateChangeCount>(
      apiPath`caches/${cache}/nars/${hash}/pin?include_referenced_paths=${includeReferencedPaths}`,
      {},
    );
  }

  unpinCacheNar(cache: string, hash: string, includeReferencedPaths: boolean): Observable<CachedPathPinStateChangeCount> {
    return this.api.delete<CachedPathPinStateChangeCount>(
      apiPath`caches/${cache}/nars/${hash}/pin?include_referenced_paths=${includeReferencedPaths}`,
    );
  }

  getInvitations(cache: string): Observable<PendingInvitationItem[]> {
    return this.api.get<PendingInvitationItem[]>(apiPath`caches/${cache}/invitations`);
  }

  revokeInvitation(cache: string, user: string): Observable<string> {
    return this.api.delete<string>(apiPath`caches/${cache}/invitations`, { user });
  }

  getSubscribers(cache: string): Observable<CacheSubscribersResponse> {
    return this.api.get<CacheSubscribersResponse>(apiPath`caches/${cache}/subscribers`);
  }

  getSubscriptionRequests(cache: string): Observable<SubscriptionRequestItem[]> {
    return this.api.get<SubscriptionRequestItem[]>(apiPath`caches/${cache}/subscription-requests`);
  }

  approveSubscriptionRequest(cache: string, project: string, mode: CacheSubscriptionMode): Observable<string> {
    return this.api.post<string>(apiPath`caches/${cache}/subscription-requests/${project}`, { mode });
  }

  denySubscriptionRequest(cache: string, project: string): Observable<string> {
    return this.api.delete<string>(apiPath`caches/${cache}/subscription-requests/${project}`);
  }

  getAccess(cache: string): Observable<PersonWithAccessToProjectOrCache[]> {
    return this.api.get<PersonWithAccessToProjectOrCache[]>(apiPath`caches/${cache}/access`);
  }

  addMember(cache: string, user: string, role: string, addNow: boolean): Observable<string> {
    const request: AddMemberRequest = { user, role, add_as_member_immediately: addNow };
    return this.api.post<string>(apiPath`caches/${cache}/members`, request);
  }

  updateMember(cache: string, user: string, role: string): Observable<string> {
    return this.api.patch<string>(apiPath`caches/${cache}/members`, { user, role });
  }

  removeMember(cache: string, user: string): Observable<string> {
    return this.api.delete<string>(apiPath`caches/${cache}/members`, { user });
  }

  removeOwnMembership(cache: string): Observable<string> {
    return this.api.delete<string>(apiPath`caches/${cache}/members/me`);
  }

  keysAndWorkers(cache: string): Observable<KeyOrWorkerWithAccessToProjectOrCache[]> {
    return this.api.get<KeyOrWorkerWithAccessToProjectOrCache[]>(apiPath`caches/${cache}/access/keys`);
  }

  getRoles(cache: string): Observable<RoleListResponse_CacheRoleOwner> {
    return this.api.get<RoleListResponse_CacheRoleOwner>(apiPath`caches/${cache}/roles`);
  }

  createRole(cache: string, data: CreateRoleRequest): Observable<RoleResponse_CacheRoleOwner> {
    return this.api.post<RoleResponse_CacheRoleOwner>(apiPath`caches/${cache}/roles`, data);
  }

  updateRole(cache: string, roleId: string, data: PatchRoleRequest): Observable<RoleResponse_CacheRoleOwner> {
    return this.api.patch<RoleResponse_CacheRoleOwner>(apiPath`caches/${cache}/roles/${roleId}`, data);
  }

  deleteRole(cache: string, roleId: string): Observable<boolean> {
    return this.api.delete<boolean>(apiPath`caches/${cache}/roles/${roleId}`);
  }
}
