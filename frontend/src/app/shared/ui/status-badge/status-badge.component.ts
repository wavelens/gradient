/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, input, computed, booleanAttribute, ChangeDetectionStrategy } from '@angular/core';
import { PHASE_COLOR, type StatusPhase } from '@shared/evaluation';
import { StatusIconComponent } from '../status-icon/status-icon.component';

@Component({
  selector: 'gr-status-badge',
  standalone: true,
  imports: [StatusIconComponent],
  template: `
    <span class="status-badge" [class.has-no-background]="noBackground()" [attr.data-phase]="phase()" [style.--phase-color]="statusPhaseColor()">
      <gr-status-icon [phase]="phase()" [prioritized]="prioritized()" size="sm" />
      <span class="label">{{ label() }}</span>
    </span>
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './status-badge.component.scss',
})
export class StatusBadgeComponent {
  phase = input.required<StatusPhase>();
  label = input.required<string>();
  prioritized = input(false);
  noBackground = input(false, { transform: booleanAttribute });
  protected readonly statusPhaseColor = computed(() => PHASE_COLOR[this.phase()]);
}
