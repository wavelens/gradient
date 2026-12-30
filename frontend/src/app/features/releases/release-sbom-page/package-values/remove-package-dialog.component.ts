/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, computed, inject, input, output, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import type { AnswerRequest, PackageRow } from '@core/models';
import { NotifyService } from '@core/services/notify.service';
import { ButtonComponent, DialogComponent, FormFieldComponent, InputDirective, SubmitDirective } from '@gradient/ui/ui';
import { OtherReleasesChoiceComponent } from '../../package-question-step/other-releases-choice.component';
import { getReleaseScopeText } from '../answer-scope';
import { type ReleaseAnswerContext, answerErrorText } from '../release-answer-context';
import { submitAnswers } from '../submit-answer';

@Component({
  selector: 'app-remove-package-dialog',
  imports: [ButtonComponent, DialogComponent, FormFieldComponent, FormsModule, InputDirective, OtherReleasesChoiceComponent, SubmitDirective],
  template: `
    <gr-dialog #removeDialog header="Not part of the product" [(visible)]="visible" (hide)="hide.emit()" [error]="missingPackageText() ?? error()" [busy]="context().saving()" [confirmDiscard]="!!reason().trim()">
      <div class="gr-form-group">
        <p>{{ package().name }} {{ package().version }} is not part of the product.</p>
        <gr-form-field label="Reason" for="remove-package-reason" required>
          <textarea grInput id="remove-package-reason" rows="2" [ngModel]="reason()" (ngModelChange)="reason.set($event)"></textarea>
        </gr-form-field>
        @if (context().otherReleases.length) {
          <app-other-releases-choice [releases]="context().otherReleases" [(selected)]="otherReleases" />
        }
        <p class="muted">{{ releaseScopeText() }}</p>
      </div>
      <div grDialogFooter>
        <button grButton label="Cancel" severity="secondary" [disabled]="context().saving()" (click)="removeDialog.close()"></button>
        <button grButton icon="check" label="Leave out" [loading]="context().saving()" [disabledReason]="blockedReason()" (grSubmit)="save()"></button>
      </div>
    </gr-dialog>
  `,
  styles: '.muted { color: var(--gr-text-secondary); }',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class RemovePackageDialog {
  private readonly destroyRef = inject(DestroyRef);
  private readonly notify = inject(NotifyService);

  readonly context = input.required<ReleaseAnswerContext>();
  readonly package = input.required<PackageRow>();
  readonly missingPackageText = input<string | null>(null);
  readonly hide = output<void>();

  protected readonly visible = signal(true);
  protected readonly reason = signal('');
  protected readonly otherReleases = signal<string[]>([]);
  protected readonly releaseScopeText = computed(() => getReleaseScopeText(this.context().releaseScope, this.context(), this.otherReleases()));
  protected readonly error = signal<string | null>(null);
  protected readonly blockedReason = computed(() => this.missingPackageText() ?? (this.reason().trim() ? null : 'Enter a reason'));

  protected save(): void {
    const reason = this.reason().trim();
    if (this.context().saving() || this.blockedReason()) return;
    const context = this.context();
    const { id, name } = this.package();
    this.error.set(null);
    const answer: AnswerRequest = { package: id, field: 'included', question: null, value: false, reason };
    context.runWhileSaving(submitAnswers(context.changeSender, [answer], this.otherReleases(), `${name} is not part of the product`)).subscribe({
      next: (result) => {
        this.visible.set(false);
        context.showAnswerSaved(result, [answer]);
      },
      error: (error: unknown) => {
        const failureText = 'Failed to save the answer';
        if (this.destroyRef.destroyed) this.notify.failure(failureText, error);
        else this.error.set(answerErrorText(error, failureText));
      },
    });
  }
}
