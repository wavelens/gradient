/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { ActivatedRouteSnapshot, Data } from '@angular/router';

export function getInnermostRouteData(route: ActivatedRouteSnapshot): Data {
  return route.firstChild ? getInnermostRouteData(route.firstChild) : route.data;
}
