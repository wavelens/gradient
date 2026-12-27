/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { SegmentedBarComponent } from './segmented-bar.component';
import { ratioSegments } from './ratio-segments';
import { BuildStatusCounts } from '@core/models';

function counts(p: Partial<BuildStatusCounts>): BuildStatusCounts {
  return { completed: 0, failed: 0, building: 0, queued: 0, substituted: 0, aborted: 0, dependency_failed: 0, ...p };
}

describe('SegmentedBarComponent', () => {
  let fixture: ComponentFixture<SegmentedBarComponent>;

  beforeEach(async () => {
    await TestBed.configureTestingModule({ imports: [SegmentedBarComponent] }).compileComponents();
    fixture = TestBed.createComponent(SegmentedBarComponent);
  });

  const widths = () => [...fixture.nativeElement.querySelectorAll('.seg')].map((s: HTMLElement) => [s.className.replace(' seg-pulsing', ''), s.style.width]);

  it('Draw all segments proportionally. Aborted segments use gray. No replacement build.', () => {
    fixture.componentRef.setInput('counts', counts({ completed: 3, failed: 1, substituted: 9000, aborted: 4 }));
    fixture.detectChanges();
    expect(widths()).toEqual([
      ['seg seg-completed', '37.5%'],
      ['seg seg-failed', '12.5%'],
      ['seg seg-blocked', '0%'],
      ['seg seg-aborted', '50%'],
      ['seg seg-building', '0%'],
      ['seg seg-queued', '0%'],
    ]);
  });

  it('draws builds blocked by a failed dependency apart from failed and aborted builds', () => {
    fixture.componentRef.setInput('counts', counts({ completed: 1, failed: 1, aborted: 1, dependency_failed: 1 }));
    fixture.detectChanges();
    const labels = Object.fromEntries(fixture.componentInstance.shown().map((s) => [s.tone, s.label]));
    expect(labels).toEqual(expect.objectContaining({ failed: '1 failed', blocked: '1 blocked', aborted: '1 aborted' }));
  });

  /// An endless animation on a segment without width cannot leave the main thread,
  /// and then repaints the page on every frame.
  it('pulses the building segment only while it has width', () => {
    const pulsing = () => fixture.nativeElement.querySelectorAll('.seg-pulsing').length;
    fixture.componentRef.setInput('counts', counts({ completed: 3 }));
    fixture.detectChanges();
    expect(pulsing()).toBe(0);

    fixture.componentRef.setInput('counts', counts({ completed: 3, building: 1 }));
    fixture.detectChanges();
    expect(pulsing()).toBe(1);
  });

  it('names the dependencies among the building builds in the tooltip of the building segment', () => {
    fixture.componentRef.setInput('counts', counts({ completed: 3, building: 27 }));
    fixture.componentRef.setInput('buildingDependencies', 26);
    fixture.detectChanges();
    const labels = Object.fromEntries(fixture.componentInstance.shown().map((s) => [s.tone, s.label]));
    expect(labels).toEqual(expect.objectContaining({ completed: '3 completed', building: '27 building (26 dependencies)' }));
  });

  it('keeps the building segment visible however many other builds there are', () => {
    const minWidth = () => (fixture.nativeElement.querySelector('.seg-building') as HTMLElement).style.minWidth;
    fixture.componentRef.setInput('counts', counts({ completed: 40000, building: 27 }));
    fixture.detectChanges();
    expect(minWidth()).toBe('6px');
    fixture.componentRef.setInput('counts', counts({ completed: 40000 }));
    fixture.detectChanges();
    expect(minWidth()).toBe('');
  });

  it('draws a progress ratio at its exact width', () => {
    fixture.componentRef.setInput('segments', ratioSegments(1, 200));
    fixture.detectChanges();
    const done = fixture.nativeElement.querySelector('.seg-building') as HTMLElement;
    expect([done.style.width, done.style.minWidth]).toEqual(['0.5%', '']);
  });

  it('renders a single full green segment when work finished entirely via substitution', () => {
    fixture.componentRef.setInput('counts', counts({ substituted: 100 }));
    fixture.detectChanges();
    expect(widths()).toEqual([['seg seg-completed', '100%']]);
  });

  it('draws the empty track when all counts are zero', () => {
    fixture.componentRef.setInput('counts', counts({}));
    fixture.detectChanges();
    expect(fixture.nativeElement.querySelector('.seg-empty')).toBeTruthy();
  });

  it('shows an instant custom tooltip with the hovered segment count', () => {
    fixture.componentRef.setInput('counts', counts({ completed: 3, failed: 1 }));
    fixture.detectChanges();
    const seg = fixture.nativeElement.querySelector('.seg-completed') as HTMLElement;
    seg.dispatchEvent(new MouseEvent('mouseenter'));
    fixture.detectChanges();
    const tip = fixture.nativeElement.querySelector('.tipbox') as HTMLElement;
    expect(tip?.textContent?.trim()).toBe('3 completed');
    fixture.nativeElement.querySelector('.segbar')!.dispatchEvent(new MouseEvent('mouseleave'));
    fixture.detectChanges();
    expect(fixture.nativeElement.querySelector('.tipbox')).toBeNull();
  });

  it('draws a byte download as a building part and an idle remainder without hover', () => {
    fixture.componentRef.setInput('segments', ratioSegments(512, 2048));
    fixture.detectChanges();
    expect(widths()).toEqual([['seg seg-building', '25%'], ['seg seg-queued', '75%']]);
    expect(fixture.nativeElement.querySelector('.segbar').classList).not.toContain('segbar--build-status-counts');
    fixture.nativeElement.querySelector('.seg-building').dispatchEvent(new MouseEvent('mouseenter'));
    fixture.detectChanges();
    expect(fixture.nativeElement.querySelector('.tipbox')).toBeNull();
  });

  it('fills a download of unknown size with one building segment', () => {
    fixture.componentRef.setInput('segments', ratioSegments(512, null));
    fixture.detectChanges();
    expect(widths()).toEqual([['seg seg-building', '100%']]);
  });
});
