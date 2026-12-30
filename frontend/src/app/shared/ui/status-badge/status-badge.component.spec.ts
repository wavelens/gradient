/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { PHASE_COLOR } from '@shared/evaluation';
import { StatusBadgeComponent } from './status-badge.component';

describe('StatusBadgeComponent', () => {
  it('colours the badge and its icon by phase and shows the label', () => {
    const fixture = TestBed.createComponent(StatusBadgeComponent);
    fixture.componentRef.setInput('phase', 'failure');
    fixture.componentRef.setInput('label', 'Failed');
    fixture.detectChanges();

    const badge = (fixture.nativeElement as HTMLElement).querySelector('.status-badge');
    expect(badge?.getAttribute('data-phase')).toBe('failure');
    expect(badge?.querySelector('gr-status-icon')?.getAttribute('data-phase')).toBe('failure');
    expect(badge?.textContent?.trim()).toBe('Failed');
    const icon = badge?.querySelector<HTMLElement>('gr-status-icon');
    expect((badge as HTMLElement).style.getPropertyValue('--phase-color')).toBe(PHASE_COLOR.failure);
    expect(icon?.style.getPropertyValue('--phase-color')).toBe(PHASE_COLOR.failure);
  });

  it('keeps the icon and the label without a background', () => {
    const fixture = TestBed.createComponent(StatusBadgeComponent);
    fixture.componentRef.setInput('phase', 'success');
    fixture.componentRef.setInput('label', 'Complete');
    fixture.componentRef.setInput('noBackground', true);
    fixture.detectChanges();

    const badge = (fixture.nativeElement as HTMLElement).querySelector('.status-badge');
    expect(badge?.classList).toContain('has-no-background');
    expect(badge?.querySelector('gr-status-icon')).not.toBeNull();
    expect(badge?.textContent?.trim()).toBe('Complete');
  });
});
