/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable } from 'rxjs';
import { ApiService } from './api.service';
import { apiPath, appendQueryParams } from './api-path';
import { SearchHit } from '@core/models';

@Injectable({ providedIn: 'root' })
export class SearchService {
  private api = inject(ApiService);

  search(q: string, limit?: number): Observable<SearchHit[]> {
    return this.api.get<SearchHit[]>(appendQueryParams(apiPath`search`, { q, limit }));
  }
}
