/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, afterNextRender, computed, inject, input, linkedSignal, output, viewChild } from '@angular/core';
import { rxResource } from '@angular/core/rxjs-interop';
import type { PackageRow, ReleaseSbomResponse, SbomPackageDetails } from '@core/models';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { ButtonComponent, MessageBannerComponent } from '@gradient/ui/ui';
import { PackageQuestionStep } from '../../package-question-step/package-question-step.component';
import type { QuestionDraft } from '../../package-question-step/question-draft';
import { submitQuestionAnswer } from '../../package-question-step/submit-question-answer';
import { getQuestionKey, productPackageId } from '../open-sbom-questions-by-kind';
import { type ReleaseAnswerContext, answerErrorText } from '../release-answer-context';
import { missingPackageText } from './editable-package-values';
import { type ValueChangeQuestion, buildLicenseChangeQuestion, buildUnansweredValueChangeQuestion, findNewestValue, savedValueChangedText, serializeAnswer } from './value-change-question';

@Component({
  selector: 'app-package-value-change',
  imports: [ButtonComponent, MessageBannerComponent, PackageQuestionStep],
  template: `
    <button grButton type="button" severity="secondary" size="small" icon="arrow_back" label="Back" [disabled]="context().saving()" (click)="cancel()"></button>
    @if (replacesNewerValue()) {
      <gr-message-banner type="warning">{{ savedValueChangedText }}</gr-message-banner>
    }
    @if (shown(); as shown) {
      <app-package-question-step
        [project]="context().project"
        [task]="context().task"
        [release]="context().release"
        [evaluation]="context().evaluation"
        [question]="shown.question"
        [heading]="shown.heading"
        [nameOf]="context().nameOf"
        [packageNameWithVersion]="context().nameOf"
        [canEdit]="context().canEdit"
        [manufacturer]="context().manufacturer"
        [customLicenses]="context().customLicenses"
        [readers]="context().readers"
        [otherReleases]="context().otherReleases"
        [releasesByVersion]="context().releasesByVersion"
        [saving]="context().saving()"
        [error]="blockedText() ?? error()"
        isLast
        [draft]="draft()"
        (draftChange)="storeDraft($event)"
        (save)="save()"
      />
    }
  `,
  styles: `
    :host {
      display: grid;
      gap: 1rem;
      min-width: 0;
    }

    button { justify-self: start; }

    gr-message-banner ::ng-deep .message-banner { margin-bottom: 0; }

    @media (max-width: 767px) {
      button { display: none; }
    }
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class PackageValueChangeComponent {
  private readonly api = inject(SbomApiService);
  private readonly destroyRef = inject(DestroyRef);
  private readonly notify = inject(NotifyService);

  readonly context = input.required<ReleaseAnswerContext>();
  readonly page = input.required<ReleaseSbomResponse>();
  readonly change = input.required<ValueChangeQuestion>();
  readonly closed = output<void>();

  private readonly step = viewChild(PackageQuestionStep);
  private readonly key = computed(() => getQuestionKey(this.change().question));
  protected readonly error = linkedSignal<string, string | null>({ source: this.key, computation: () => null });
  private readonly unsaved = computed(() => this.context().unsavedValueDrafts().get(this.key()));
  protected readonly draft = computed(() => this.unsaved()?.draft ?? this.shown().draft);
  private readonly packageId = computed(() => this.change().question.package);
  private readonly isProduct = computed(() => this.packageId() === productPackageId);

  protected readonly package = computed(() => this.page().packages.find(({ id }) => id === this.packageId()));
  private readonly lastFoundPackage = linkedSignal<{ id: string; found: PackageRow | undefined }, PackageRow | undefined>({
    source: () => ({ id: this.packageId(), found: this.package() }),
    computation: ({ id, found }, previous) => found ?? (previous?.source.id === id ? previous.value : undefined),
  });
  private readonly details = rxResource({
    params: () => (this.package() ? { release: this.context().release, id: this.packageId(), packages: this.page().packages } : undefined),
    stream: ({ params }) => this.api.getReleasePackage(params.release, params.id),
  });
  private readonly newestDetails = linkedSignal<{ id: string; loaded: SbomPackageDetails | null }, SbomPackageDetails | null>({
    source: () => ({ id: this.packageId(), loaded: this.details.hasValue() ? this.details.value() : null }),
    computation: ({ id, loaded }, previous) => loaded ?? (previous?.value?.id === id ? previous.value : null),
  });
  private readonly newest = computed(() => {
    const { nameOf } = this.context();
    if (this.isProduct()) return buildLicenseChangeQuestion(this.page(), nameOf);
    const details = this.newestDetails();
    if (!details) return this.change();
    const open = this.page().questions.find((question) => getQuestionKey(question) === this.key());
    return findNewestValue(details, this.change().question, nameOf) ?? (open ? buildUnansweredValueChangeQuestion(open, nameOf) : null);
  });
  protected readonly shown = linkedSignal<{ change: ValueChangeQuestion; newest: ValueChangeQuestion | null; hasInput: boolean }, ValueChangeQuestion>({
    source: () => ({ change: this.change(), newest: this.newest(), hasInput: !!this.unsaved() }),
    computation: ({ change, newest, hasInput }, previous) => {
      if (hasInput) return previous?.source.change === change ? previous.value : change;
      return newest ?? change;
    },
  });
  protected readonly blockedText = computed(() => {
    if (this.isProduct()) return null;
    const lastFound = this.lastFoundPackage();
    if (!this.package() && lastFound) return missingPackageText(lastFound);
    return this.newest() ? null : 'This value is no longer in this release.';
  });
  protected readonly replacesNewerValue = computed(() => {
    const unsaved = this.unsaved();
    if (!unsaved || this.blockedText()) return false;
    const newest = this.newest()?.savedValue;
    return newest !== unsaved.savedValueAtFirstInput && newest !== serializeAnswer(this.shown().question, unsaved.draft);
  });
  protected readonly savedValueChangedText = savedValueChangedText;

  constructor() {
    afterNextRender(() => this.step()?.focusHeading());
  }

  protected storeDraft(draft: QuestionDraft, { question, savedValue } = this.shown()): void {
    const key = getQuestionKey(question);
    this.context().unsavedValueDrafts.update((drafts) => new Map(drafts).set(key, { draft, savedValueAtFirstInput: drafts.get(key)?.savedValueAtFirstInput ?? savedValue }));
  }

  cancel(): void {
    if (this.context().saving()) return;
    const key = this.key();
    this.context().unsavedValueDrafts.update((drafts) => new Map([...drafts].filter(([other]) => other !== key)));
    this.closed.emit();
  }

  protected save(): void {
    const context = this.context();
    if (context.saving() || this.blockedText()) return;
    const shown = this.shown();
    const { question } = shown;
    const draft = this.draft();
    const key = this.key();
    const packageName = context.nameOf(question.package);
    const isShown = () => !this.destroyRef.destroyed && this.key() === key;
    this.error.set(null);
    context.runWhileSaving(submitQuestionAnswer({
      api: this.api,
      sbomChangeSender: context.changeSender,
      project: context.project,
      packageName,
      manufacturer: context.manufacturer,
      readers: context.readers,
      onLicenseCreated: (license) => {
        this.storeDraft({ ...draft, choice: 'license', license: license.license_ref }, shown);
        context.onLicenseCreated(license);
      },
      onManufacturerSaved: context.onManufacturerSaved,
    }, question, draft)).subscribe({
      next: (result) => {
        context.showAnswerSaved(result, [question]);
        if (isShown()) this.closed.emit();
      },
      error: (error: unknown) => {
        if (isShown()) this.error.set(answerErrorText(error, 'Failed to save the answer'));
        else this.notify.failure(`Failed to save the answer for ${packageName}`, error);
      },
    });
  }
}
