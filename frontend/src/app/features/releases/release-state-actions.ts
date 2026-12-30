/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { ProductResponse, ReleaseSummary } from '@core/models';
import { type ReleaseStateAction, type ReleaseStateNote, getReleaseStateDisplay, releaseStateNotes } from '@shared/releases';
import type { TaskTriggerAccess } from './tag-builds';

const buttonActions: readonly ReleaseStateAction[] = ['add-trigger', 'use-another-build', 'try-again'];

export interface ReleaseUserPermissions {
  canEditProducts: boolean;
  triggers: TaskTriggerAccess;
}

export function canUseStateAction(action: ReleaseStateAction, release: ReleaseSummary, product: ProductResponse, access: ReleaseUserPermissions): boolean {
  switch (action) {
    case 'open-evaluation': return !!release.evaluation;
    case 'add-trigger': return access.triggers.canManageTriggers && !access.triggers.managed;
    case 'open-product-settings': return access.canEditProducts && !product.managed;
    default: return access.canEditProducts;
  }
}

export function listReleaseStateNotes(release: ReleaseSummary, product: ProductResponse): ReleaseStateNote[] {
  const { detail } = getReleaseStateDisplay(release, product);
  return detail ? [detail, ...releaseStateNotes(release)] : releaseStateNotes(release);
}

export function listAllowedRowStateActions(release: ReleaseSummary, product: ProductResponse, access: ReleaseUserPermissions): ReleaseStateAction[] {
  return listReleaseStateNotes(release, product)
    .flatMap(({ actions }) => actions)
    .filter((action) => buttonActions.includes(action) && canUseStateAction(action, release, product, access));
}
