/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, input, signal } from '@angular/core';
import { BuildStatusCounts } from '@core/models';
import { injectOnScreen } from '@gradient/ui/ui';
import { buildingCountText } from '@shared/evaluation';

export type SegmentTone = 'completed' | 'failed' | 'blocked' | 'aborted' | 'building' | 'queued';
export interface BarSegment { tone?: SegmentTone; color?: string; pct: number; }
interface CountSegment extends BarSegment { tone: SegmentTone; label: string; }
interface Tip { text: string; x: number; }

const ORDER: SegmentTone[] = ['completed', 'failed', 'blocked', 'aborted', 'building', 'queued'];

/// A few builds building among tens of thousands would be thinner than a pixel; the bar
/// keeps this much of it visible so the stripes show that work is going on.
export const BUILDING_SEGMENT_MIN_PX = 6;

function countSegments(counts: BuildStatusCounts, buildingDependencies: number): CountSegment[] {
  const c: Record<SegmentTone, number> = { ...counts, blocked: counts.dependency_failed };
  const total = ORDER.reduce((sum, tone) => sum + c[tone], 0);
  if (total === 0) {
    return counts.substituted > 0 ? [{ tone: 'completed', pct: 100, label: `${counts.substituted} substituted` }] : [];
  }
  return ORDER.map(tone => ({
    tone,
    pct: (c[tone] / total) * 100,
    label: tone === 'building' ? buildingCountText(c.building, buildingDependencies) : `${c[tone]} ${tone}`,
  }));
}

@Component({
  selector: 'gr-segmented-bar',
  standalone: true,
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <span class="segbar" [class.segbar--build-status-counts]="!segments()" (mouseleave)="tip.set(null)">
      @for (s of shown(); track $index) {
        <i class="seg" [class]="s.tone ? 'seg-' + s.tone : ''" [class.seg-pulsing]="onScreen() && s.tone === 'building' && s.pct > 0"
           [style.width.%]="s.pct" [style.background]="s.color"
           [style.min-width.px]="!segments() && s.tone === 'building' && s.pct > 0 ? minBuildingPx : null"
           (mouseenter)="showTip($event, s.label)"></i>
      } @empty {
        <i class="seg seg-empty"></i>
      }
    </span>
    @if (tip(); as t) {
      <span class="tipbox" [style.left.px]="t.x">{{ t.text }}</span>
    }
  `,
  styleUrl: './segmented-bar.component.scss',
})
export class SegmentedBarComponent {
  counts = input<BuildStatusCounts>();
  segments = input<readonly BarSegment[]>();
  buildingDependencies = input<number>(0);

  tip = signal<Tip | null>(null);
  protected readonly onScreen = injectOnScreen();
  protected readonly minBuildingPx = BUILDING_SEGMENT_MIN_PX;

  shown = computed<readonly (BarSegment & Partial<CountSegment>)[]>(() => {
    const counts = this.counts();
    return this.segments() ?? (counts ? countSegments(counts, this.buildingDependencies()) : []);
  });

  showTip(event: Event, text?: string): void {
    if (!text) return;
    const seg = event.target as HTMLElement;
    this.tip.set({ text, x: seg.offsetLeft + seg.offsetWidth / 2 });
  }
}
