/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { BarSegment, SegmentTone } from './segmented-bar.component';

export function ratioSegments(done: number, total: number | null, tone: SegmentTone = 'building'): BarSegment[] {
  if (!total) return [{ tone, pct: 100 }];
  const pct = Math.min(1, done / total) * 100;
  return [{ tone, pct }, { tone: 'queued', pct: 100 - pct }];
}
