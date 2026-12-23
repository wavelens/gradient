/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { DOCUMENT, inject } from '@angular/core';
import { NavigationError, RedirectCommand, Router } from '@angular/router';
import { ApiError } from '@core/services/api.service';

const LAST_RELOAD_TIME_KEY = 'gradient.missingScriptLastReloadTime';
const minReloadIntervalMs = 60_000;

const SCRIPT_LOAD_ERROR =
  /dynamically imported module|Importing a module script failed|is not a valid JavaScript MIME type/i;

export function isScriptLoadError(error: unknown): boolean {
  return error instanceof TypeError && SCRIPT_LOAD_ERROR.test(error.message);
}

export function reloadOnMissingScript({ error, url }: Pick<NavigationError, 'error' | 'url'>): RedirectCommand | void {
  if (error instanceof ApiError && error.unreachable) return;
  if (url.startsWith('/error/')) return;

  const { sessionStorage, location } = inject(DOCUMENT).defaultView!;
  const lastReload = Number(sessionStorage.getItem(LAST_RELOAD_TIME_KEY) ?? 0);
  if (isScriptLoadError(error) && Date.now() - lastReload >= minReloadIntervalMs) {
    sessionStorage.setItem(LAST_RELOAD_TIME_KEY, String(Date.now()));
    if (url === `${location.pathname}${location.search}${location.hash}`) location.reload();
    else location.assign(url);
    return;
  }

  const router = inject(Router);
  return new RedirectCommand(router.createUrlTree(['/error/500'], { queryParams: { from: url } }), { browserUrl: url });
}
