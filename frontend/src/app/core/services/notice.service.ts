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
  type CreateNoticeRequest,
  type NoticeResponse,
  type NoticeScopeRef,
  type NoticePatch,
  getActiveNoticesPath,
  noticesBase,
} from '@core/models';

@Injectable({ providedIn: 'root' })
export class NoticeService {
  private api = inject(ApiService);

  active(scope: NoticeScopeRef): Observable<NoticeResponse[]> {
    return this.api.get<NoticeResponse[]>(getActiveNoticesPath(scope));
  }

  list(scope: NoticeScopeRef): Observable<NoticeResponse[]> {
    return this.api.get<NoticeResponse[]>(noticesBase(scope));
  }

  create(scope: NoticeScopeRef, body: CreateNoticeRequest): Observable<NoticeResponse> {
    return this.api.post<NoticeResponse>(noticesBase(scope), body);
  }

  update(scope: NoticeScopeRef, id: string, body: NoticePatch): Observable<NoticeResponse> {
    return this.api.patch<NoticeResponse>(apiPath`${noticesBase(scope)}/${id}`, body);
  }

  delete(scope: NoticeScopeRef, id: string): Observable<unknown> {
    return this.api.delete<unknown>(apiPath`${noticesBase(scope)}/${id}`);
  }
}
