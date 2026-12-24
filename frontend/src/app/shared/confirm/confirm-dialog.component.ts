/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, effect, inject, signal, untracked } from '@angular/core';
import { RouterLink } from '@angular/router';
import { defaultIfEmpty, take } from 'rxjs';
import { ButtonComponent, DialogComponent } from '@gradient/ui/ui';
import { apiErrorMessage } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import { CheckGroupsComponent } from '@shared/ui';
import { ConfirmService } from './confirm.service';

@Component({
  selector: 'app-confirm-dialog',
  standalone: true,
  imports: [RouterLink, ButtonComponent, CheckGroupsComponent, DialogComponent],
  template: `
    @let current = confirm.pending();
    <gr-dialog
      [header]="current?.request?.title ?? ''"
      [visible]="current !== null"
      (visibleChange)="$event || cancel()"
      [busy]="running()"
      [error]="error()"
      width="440px"
      (hide)="clearResultCallbackOnDialogHide()"
    >
      @if (current; as pending) {
        <p><strong>{{ pending.request.target }}</strong></p>
        <p>{{ pending.request.consequence }}@if (pending.request.isIrreversible) { This action is permanent.}</p>
        @if (pending.request.consequenceLink; as consequenceLink) {
          <p><a [routerLink]="consequenceLink.link" (click)="cancel()">{{ consequenceLink.label }}</a></p>
        }
        @if (pending.request.checkGroups?.length) {
          <p>{{ pending.request.checkGroupsExplanation }}</p>
          <app-check-groups [groups]="pending.request.checkGroups" [(selected)]="selectedItemIds" [disabled]="running()" />
        }
      }
      <div grDialogFooter>
        <button grButton label="Cancel" severity="secondary" [disabled]="running()" (click)="cancel()"></button>
        <button grButton [label]="current?.request?.confirmLabel ?? ''" [severity]="current?.request?.severity ?? 'danger'"
                [loading]="running()" (click)="run()"></button>
      </div>
    </gr-dialog>
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ConfirmDialogComponent {
  protected confirm = inject(ConfirmService);
  private notify = inject(NotifyService);
  protected running = signal(false);
  protected error = signal<string | null>(null);
  protected selectedItemIds = signal<string[]>([]);
  private resolveConfirmAfterDialogClosed: (() => void) | null = null;

  constructor() {
    effect(() => {
      if (this.confirm.pending()) untracked(() => this.clearResultCallbackOnDialogHide());
      untracked(() => {
        this.error.set(null);
        this.running.set(false);
        this.selectedItemIds.set([]);
      });
    });
  }

  protected clearResultCallbackOnDialogHide(): void {
    const resolve = this.resolveConfirmAfterDialogClosed;
    this.resolveConfirmAfterDialogClosed = null;
    resolve?.();
  }

  private closeDialogAndStoreResultCallback(resolve: () => void): void {
    this.resolveConfirmAfterDialogClosed = resolve;
    this.confirm.pending.set(null);
  }

  protected cancel(): void {
    if (this.running()) return;
    const pending = this.confirm.pending();
    if (pending) this.closeDialogAndStoreResultCallback(() => pending.settle(null));
  }

  protected run(): void {
    const pending = this.confirm.pending();
    if (!pending || this.running()) return;
    this.running.set(true);
    this.error.set(null);
    pending.request.action(this.selectedItemIds()).pipe(take(1), defaultIfEmpty(undefined)).subscribe({
      next: (value) => {
        if (this.confirm.pending() !== pending) return;
        this.running.set(false);
        this.closeDialogAndStoreResultCallback(() => pending.settle({ value }));
      },
      error: (error: unknown) => {
        const failure = pending.request.failure ?? 'Action failed';
        if (this.confirm.pending() !== pending) {
          this.notify.failure(failure, error);
          return;
        }
        this.running.set(false);
        this.error.set(apiErrorMessage(error, failure));
      },
    });
  }
}
