/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, computed, inject, input, output, signal, viewChild } from '@angular/core';
import { FormsModule } from '@angular/forms';
import type { AnswerPackage, AnswerRequest, SbomPackageDetails } from '@core/models';
import { NotifyService } from '@core/services/notify.service';
import { ButtonComponent, DialogComponent, MessageBannerComponent, SelectButtonComponent, SubmitDirective } from '@gradient/ui/ui';
import { rememberSaveUntilLoaded } from '@shared/spdx-license-search-box/remember-save-until-loaded';
import { ManualPackageList } from '../../package-question-step/manual-package-list.component';
import { OtherReleasesChoiceComponent } from '../../package-question-step/other-releases-choice.component';
import { listPackages } from '../../package-question-step/question-choices';
import { type AnswerPackageDraft, draftPackages, filledPackages, getManualPackageError } from '../../package-question-step/question-draft';
import { getReleaseScopeText } from '../answer-scope';
import { type ReleaseAnswerContext, answerErrorText } from '../release-answer-context';
import { submitAnswers } from '../submit-answer';
import { savedValueChangedText } from './value-change-question';

type ManualPackageAddition = 'inside' | 'not-delivered';

interface ChangedPackageList {
  packages: AnswerPackageDraft[];
  savedBefore: AnswerPackageDraft[];
}

const additions: { label: string; value: ManualPackageAddition }[] = [
  { label: 'Inside', value: 'inside' },
  { label: 'Needed, but not delivered', value: 'not-delivered' },
];

const isSameList = (a: readonly AnswerPackageDraft[], b: readonly AnswerPackageDraft[]) => JSON.stringify(filledPackages(a)) === JSON.stringify(filledPackages(b));

@Component({
  selector: 'app-add-package-dialog',
  imports: [ButtonComponent, DialogComponent, FormsModule, ManualPackageList, MessageBannerComponent, OtherReleasesChoiceComponent, SelectButtonComponent, SubmitDirective],
  template: `
    <gr-dialog #addDialog [header]="'Add packages to ' + details().name.value" width="560px" [(visible)]="visible" (hide)="hide.emit()" [error]="missingPackageText() ?? error()" [busy]="context().saving()"
               [confirmDiscard]="!!changedAdditions().length">
      <div class="fields">
        <gr-select-button ariaLabel="Kind" [options]="additions" [allowEmpty]="false" [ngModel]="addition()" (ngModelChange)="addition.set($event)" />
        @if (replacesNewerList()) {
          <gr-message-banner type="warning">{{ savedValueChangedText }}</gr-message-banner>
        }
        <app-manual-package-list [customLicenses]="context().customLicenses" showPurlAndCpeFields [notDelivered]="addition() === 'not-delivered'" [allowEmptyList]="!!savedPackages()[addition()].length"
                                 [packages]="packages()" (packagesChange)="change($event)" />
        @if (context().otherReleases.length) {
          <app-other-releases-choice [releases]="context().otherReleases" [(selected)]="otherReleases" />
        }
        <p class="muted">{{ releaseScopeText() }}</p>
      </div>
      <div grDialogFooter>
        <button grButton label="Cancel" severity="secondary" [disabled]="context().saving()" (click)="addDialog.close()"></button>
        <button grButton icon="check" label="Save" [loading]="context().saving() || saveWait.saveWaitingForLicenseLists()" [disabledReason]="blockedReason()" (grSubmit)="save()"></button>
      </div>
    </gr-dialog>
  `,
  styles: `
    .fields {
      display: grid;
      gap: 1rem;
      min-width: 0;
    }

    p { margin: 0; }

    .muted { color: var(--gr-text-secondary); }

    gr-message-banner ::ng-deep .message-banner { margin-bottom: 0; }
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class AddPackageDialog {
  private readonly destroyRef = inject(DestroyRef);
  private readonly notify = inject(NotifyService);

  readonly context = input.required<ReleaseAnswerContext>();
  readonly details = input.required<SbomPackageDetails>();
  readonly missingPackageText = input<string | null>(null);
  readonly hide = output<void>();

  private readonly addDialog = viewChild(DialogComponent);

  protected readonly additions = additions;
  protected readonly savedValueChangedText = savedValueChangedText;
  protected readonly visible = signal(true);
  protected readonly addition = signal<ManualPackageAddition>('inside');
  protected readonly otherReleases = signal<string[]>([]);
  protected readonly releaseScopeText = computed(() => getReleaseScopeText(this.context().releaseScope, this.context(), this.otherReleases()));
  protected readonly error = signal<string | null>(null);
  private readonly changedLists = signal<Partial<Record<ManualPackageAddition, ChangedPackageList>>>({});

  protected readonly savedPackages = computed<Record<ManualPackageAddition, AnswerPackageDraft[]>>(() => {
    const savedList = (addition: ManualPackageAddition) =>
      draftPackages((this.details().answers.find(({ field, question }) => field === 'added_packages' && question === addition)?.full_typed_value ?? []) as AnswerPackage[]);
    return { inside: savedList('inside'), 'not-delivered': savedList('not-delivered') };
  });
  protected readonly packages = computed<AnswerPackageDraft[]>(() => this.changedLists()[this.addition()]?.packages ?? this.savedPackages()[this.addition()]);
  protected readonly replacesNewerList = computed(() => {
    const changed = this.changedLists()[this.addition()];
    return !!changed && !isSameList(changed.savedBefore, this.savedPackages()[this.addition()]);
  });
  protected readonly changedAdditions = computed(() =>
    additions.map(({ value }) => value).filter((addition) => {
      const changed = this.changedLists()[addition];
      return !!changed && !isSameList(changed.packages, this.savedPackages()[addition]);
    }),
  );
  protected readonly blockedReason = computed(() => {
    const missing = this.missingPackageText();
    if (missing) return missing;
    const changed = this.changedAdditions();
    if (!changed.length) return getManualPackageError(this.packages()) ?? 'Enter a package';
    return changed.map((addition) => getManualPackageError(this.changedLists()[addition]!.packages)).find(Boolean) ?? null;
  });

  protected readonly saveWait = rememberSaveUntilLoaded({
    licenses: () => this.changedAdditions().flatMap((addition) => this.changedLists()[addition]!.packages.map(({ license }) => license)),
    input: () => [this.details().id, this.addition(), this.changedLists(), this.otherReleases()],
    save: () => this.save(),
    isLeavingForm: () => !this.visible() || !!this.addDialog()?.isDiscardChangesPromptVisible(),
  });

  protected change(packages: AnswerPackageDraft[]): void {
    const addition = this.addition();
    const savedBefore = this.changedLists()[addition]?.savedBefore ?? this.savedPackages()[addition];
    this.changedLists.update((lists) => ({ ...lists, [addition]: { packages, savedBefore } }));
  }

  protected save(): void {
    if (this.context().saving() || this.blockedReason() || this.saveWait.saveWaitsForLicenseLists()) return;
    const context = this.context();
    const answers = this.changedAdditions().map((addition) => {
      const value = filledPackages(this.changedLists()[addition]!.packages);
      return { package: this.details().id, field: 'added_packages', question: addition, value } satisfies AnswerRequest;
    });
    const text = listPackages(answers.flatMap(({ value }) => value)) || 'No added packages';
    this.error.set(null);
    context.runWhileSaving(submitAnswers(context.changeSender, answers, this.otherReleases(), text)).subscribe({
      next: (result) => {
        this.visible.set(false);
        context.showAnswerSaved(result, answers);
      },
      error: (error: unknown) => {
        const failureText = 'Failed to save the packages';
        if (this.destroyRef.destroyed) this.notify.failure(failureText, error);
        else this.error.set(answerErrorText(error, failureText));
      },
    });
  }
}
