/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, inject, input, output } from '@angular/core';
import { toSignal } from '@angular/core/rxjs-interop';
import { filter, map } from 'rxjs';
import { NgTemplateOutlet } from '@angular/common';
import { NavigationEnd, Router, RouterLink, type UrlTree } from '@angular/router';
import { withNextPath } from '@shared/routing';
import { ButtonComponent, EmptyStateComponent, MessageBannerComponent } from '@gradient/ui/ui';
import type { WaitingReason } from '@core/models';
import { type WaitingAccess, explainWaiting } from '@shared/evaluation';
import { ProjectReadinessCardComponent } from '../project-readiness/project-readiness-card.component';

@Component({
  selector: 'gr-waiting-notice',
  standalone: true,
  imports: [NgTemplateOutlet, RouterLink, ButtonComponent, EmptyStateComponent, MessageBannerComponent, ProjectReadinessCardComponent],
  template: `
    @let e = explanation();
    @if (banner()) {
      <gr-message-banner type="warning" icon="pause_circle" [compact]="compact()">
        @if (subjectLabel(); as label) {
          @if (subjectLink(); as link) { <a class="waiting-subject" [routerLink]="link">{{ label }}</a> } @else { <span class="waiting-subject">{{ label }}</span> }
        }
        <strong>{{ e.title }}</strong> {{ e.detail }}
        <ng-container *ngTemplateOutlet="details" />
      </gr-message-banner>
    } @else {
      <gr-empty-state flat icon="pause_circle" [title]="e.title" [message]="e.detail">
        <ng-container *ngTemplateOutlet="details" />
      </gr-empty-state>
    }
    <ng-template #details>
      @if (e.requirements.length) {
        <ul class="waiting-requirements">
          @for (requirement of e.requirements; track requirement) { <li>{{ requirement }}</li> }
        </ul>
      }
      @if (e.showProjectReadinessRows) {
        <gr-project-readiness-card class="waiting-readiness" [project]="project()" [projectPermissions]="access().projectPermissions" [returnPath]="currentUrl()" />
      }
      @let nextStepActionButton = e.showProjectReadinessRows ? null : e.action;
      @if (nextStepActionButton || pendingJobLink()) {
        <div class="waiting-next">
          @if (nextStepActionButton; as action) {
            @if (action.kind === 'link') {
              <a grButton size="small" [label]="action.label" [icon]="action.icon" [routerLink]="nextStepLinkUrlTree()"></a>
            } @else {
              <button grButton size="small" [label]="action.label" [icon]="action.icon"
                      [loading]="busy()" [disabled]="busy()" (click)="start.emit()"></button>
            }
          }
          @if (pendingJobLink(); as jobLink) {
            <a grButton size="small" severity="secondary" label="Show job" icon="work" [routerLink]="jobLink"></a>
          }
        </div>
      }
      @if (!e.action && e.hint) {
        <p class="waiting-next waiting-hint">{{ e.hint }}</p>
      }
    </ng-template>
  `,
  styleUrl: './waiting-notice.component.scss',
  host: { '[class.waiting-notice--banner]': 'banner()' },
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class WaitingNoticeComponent {
  reason = input<WaitingReason | null | undefined>(null);
  project = input.required<string>();
  access = input.required<WaitingAccess>();
  banner = input(false, { transform: booleanAttribute });
  compact = input(false, { transform: booleanAttribute });
  subjectLabel = input<string | null>(null);
  subjectLink = input<UrlTree | null>(null);
  pendingJobLink = input<UrlTree | null>(null);
  busy = input(false, { transform: booleanAttribute });
  start = output<void>();

  private router = inject(Router);
  protected currentUrl = toSignal(this.router.events.pipe(filter((event) => event instanceof NavigationEnd), map(() => this.router.url)), {
    initialValue: this.router.url,
  });
  protected nextStepLinkUrlTree = computed(() => {
    const action = this.explanation().action;
    return action?.kind === 'link' ? withNextPath(action.link, this.currentUrl()) : null;
  });

  protected explanation = computed(() => explainWaiting(this.reason(), this.project(), this.access()));
}
