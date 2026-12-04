/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { BadgeSeverity } from '@gradient/ui/ui';
import { serverTime } from '@shared/text';

const DAY_MS = 24 * 60 * 60 * 1000;

// Age colors follow status.nixos.org. Under 3 days old is fresh. Under 10 days old is stale. Anything older is old.
export function channelAgeSeverity(advancedAt: string, now: number): BadgeSeverity {
  const ageMs = now - serverTime(advancedAt).getTime();
  if (ageMs < 3 * DAY_MS) return 'success';
  if (ageMs < 10 * DAY_MS) return 'warning';
  return 'danger';
}
