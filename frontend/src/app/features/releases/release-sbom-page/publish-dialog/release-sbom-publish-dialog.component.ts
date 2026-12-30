/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, computed, inject, input, linkedSignal, output, signal } from '@angular/core';
import { rxResource, takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { FormsModule } from '@angular/forms';
import { RouterLink } from '@angular/router';
import { Observable, of, switchMap, tap } from 'rxjs';
import type { ProductResponse, PublishedSbom, ReleaseSummary } from '@core/models';
import { apiErrorMessage } from '@core/services/api.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { ButtonComponent, DialogComponent, FormFieldComponent, InputDirective, MessageBannerComponent, SubmitDirective } from '@gradient/ui/ui';
import { MANAGED_ITEM_DISABLED_REASON, ManagedDisableDirective } from '@shared/access';
import { isReadyReleaseWithUnknownPackage, storePathWithoutPackageText, unreadLockFilesText } from '@shared/releases';
import { links } from '@shared/routing';
import { plural } from '@shared/text';
import { StatusBadgeComponent } from '@shared/ui';
import { getContactError } from '../../package-question-step/question-draft';
import type { PackageUnknownOrMissingFilter } from '../all-packages/packages-missing-references';
import { PublishedVersionChanges } from '../published-versions/published-version-changes.component';
import { changesSinceLabel, formatChangeCounts, getSbomChangeCounts } from '../published-versions/sbom-changes-texts';
import { type ReleaseAnswerContext, isReleaseChangedMeanwhile } from '../release-answer-context';
import { publishBlockReason, publishOrCheckPublished, releaseChangedText } from './publish-release-sbom';
import { buildSbomPublishRows } from './sbom-publish-rows';

interface ShownBuild {
  release: ReleaseSummary;
  packageCount: number;
  unknownDependencyPackageCount: number;
  noCpeOrRegistryAddressPackageCount: number;
}

@Component({
  selector: 'app-release-sbom-publish-dialog',
  imports: [ButtonComponent, DialogComponent, FormFieldComponent, FormsModule, InputDirective, ManagedDisableDirective, MessageBannerComponent, PublishedVersionChanges, RouterLink, StatusBadgeComponent, SubmitDirective],
  templateUrl: './release-sbom-publish-dialog.component.html',
  styleUrl: './release-sbom-publish-dialog.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ReleaseSbomPublishDialog {
  private readonly api = inject(SbomApiService);
  private readonly destroyRef = inject(DestroyRef);

  readonly context = input.required<ReleaseAnswerContext>();
  readonly product = input.required<ProductResponse>();
  readonly release = input.required<ReleaseSummary>();
  readonly packageCount = input.required<number>();
  readonly unknownDependencyPackageCount = input(0);
  readonly noCpeOrRegistryAddressPackageCount = input(0);
  readonly packagesBeingRead = input(false);
  readonly unreadLockFiles = input<readonly string[]>([]);
  readonly gitHostName = input.required<string>();
  readonly canChooseCache = input(false);
  readonly published = output<PublishedSbom>();
  readonly createRelease = output<void>();
  readonly showRowPackages = output<PackageUnknownOrMissingFilter>();

  protected readonly links = links;
  protected readonly managedReason = MANAGED_ITEM_DISABLED_REASON;
  protected readonly visible = signal(false);
  private readonly shownEvaluation = signal<string | null | undefined>(undefined);
  protected readonly hasNewerBuild = computed(() => this.visible() && this.release().evaluation !== this.shownEvaluation());
  private readonly shownBuild = linkedSignal<ShownBuild & { isNewer: boolean }, ShownBuild>({
    source: () => ({
      release: this.release(),
      packageCount: this.packageCount(),
      unknownDependencyPackageCount: this.unknownDependencyPackageCount(),
      noCpeOrRegistryAddressPackageCount: this.noCpeOrRegistryAddressPackageCount(),
      isNewer: this.hasNewerBuild(),
    }),
    computation: ({ isNewer, ...build }, previous) => (isNewer && previous ? previous.value : build),
  });
  private readonly unreadText = computed(() => unreadLockFilesText(this.unreadLockFiles()));
  private readonly publishError = linkedSignal(() => this.unreadText());
  protected readonly error = computed(() => (this.hasNewerBuild() ? 'A newer build replaced this one.' : this.publishError()));
  protected readonly reason = signal('');
  protected readonly company = signal('');
  protected readonly contact = signal('');

  protected readonly blockReason = computed(() => publishBlockReason(this.release(), this.packagesBeingRead(), this.unreadLockFiles()));
  protected readonly isUpToDate = computed(() => {
    const { state, published, changed_since_published: isChanged, reading_newer_build: readsNewerBuild } = this.release();
    return state.type === 'ready' && !!published && !isChanged && !readsNewerBuild && !this.unreadText();
  });
  protected readonly label = computed(() => (this.release().published ? 'Publish update' : 'Publish'));
  protected readonly openQuestions = computed(() => {
    const { state } = this.shownBuild().release;
    return state.type === 'ready' ? state.open_questions : 0;
  });
  protected readonly requiresPublishReason = computed(() => !!this.openQuestions() || isReadyReleaseWithUnknownPackage(this.shownBuild().release.state));
  protected readonly gapsText = computed(() => {
    if (!this.requiresPublishReason() || !this.product().publish_only_when_complete) return null;
    const count = this.openQuestions();
    const incompleteReasonText = count ? `${plural(count, 'question')} ${count === 1 ? 'remains' : 'remain'} unresolved` : storePathWithoutPackageText;
    return `This product can publish only complete SBOMs. ${incompleteReasonText}.`;
  });
  private readonly releaseId = computed(() => this.release().id);
  protected readonly lastPublishedChanges = rxResource({
    params: () => (this.visible() && !this.gapsText() ? { release: this.releaseId(), evaluation: this.shownEvaluation() } : undefined),
    stream: ({ params }) => this.api.getSbomDiff(params.release),
  });
  protected readonly comparisonLoadOrErrorText = computed(() => {
    if (this.lastPublishedChanges.isLoading()) return 'Comparing with the last published SBOM';
    return this.lastPublishedChanges.error() ? 'Failed to compare with the last published SBOM' : null;
  });
  protected readonly changeSummary = computed(() => {
    const comparison = this.lastPublishedChanges.hasValue() ? this.lastPublishedChanges.value() : null;
    const { compared_with: comparedWith, changes } = comparison ?? {};
    if (!comparedWith || !changes) return null;
    const { version, document_version: documentVersion } = comparedWith;
    const label = changesSinceLabel(version === this.release().version ? null : version, documentVersion);
    return { text: `${label}: ${formatChangeCounts(changes)}`, changes, hasChangedPackages: getSbomChangeCounts(changes).length > 0 };
  });
  protected readonly canPublishNow = computed(() => !this.blockReason() && !this.gapsText());
  protected readonly needsManufacturer = computed(() => {
    const { manufacturer } = this.context();
    return !manufacturer?.name || !manufacturer.contact;
  });
  protected readonly isManaged = computed(() => !!this.context().manufacturer?.managed);
  protected readonly manufacturerAccess = computed(() => ({ managed: this.isManaged(), canEdit: this.context().canEdit, canTrigger: false }));
  protected readonly prePublishFacts = computed(() => buildSbomPublishRows({
    product: this.product(),
    ...this.shownBuild(),
    openQuestions: this.openQuestions(),
    manufacturer: this.context().manufacturer,
    gitHostName: this.gitHostName(),
  }));
  protected readonly disabledReason = computed(() => {
    const blocked = this.blockReason();
    if (blocked) return blocked;
    if (this.needsManufacturer()) {
      if (this.isManaged()) return 'The manufacturer is missing';
      if (!this.company().trim()) return 'Enter the name of the company';
      const error = getContactError(this.contact());
      if (error) return error;
    }
    return this.requiresPublishReason() && !this.reason().trim() ? 'Enter a reason' : null;
  });
  protected readonly isEdited = computed(() => {
    const { manufacturer } = this.context();
    const isTyped = this.needsManufacturer() && (this.company() !== (manufacturer?.name ?? '') || this.contact() !== (manufacturer?.contact ?? ''));
    return !!this.reason().trim() || isTyped;
  });

  protected open(): void {
    const { project, manufacturer, onManufacturerSaved } = this.context();
    this.showNewestBuild();
    this.reason.set('');
    this.company.set(manufacturer?.name ?? '');
    this.contact.set(manufacturer?.contact ?? '');
    this.visible.set(true);
    this.api.getManufacturer(project).pipe(takeUntilDestroyed(this.destroyRef)).subscribe({ next: onManufacturerSaved, error: () => undefined });
  }

  protected showNewestBuild(): void {
    this.context().changeSender.markNewestPublishableStateAsShown();
    this.shownEvaluation.set(this.release().evaluation);
    this.publishError.set(null);
  }

  protected showPackages(dialog: DialogComponent, filter: PackageUnknownOrMissingFilter): void {
    dialog.close(() => this.showRowPackages.emit(filter));
  }

  protected publish(): void {
    const { project, saving, changeSender, runWhileSaving, reloadAndShow, onManufacturerSaved } = this.context();
    if (saving() || this.hasNewerBuild() || this.disabledReason() || this.gapsText()) return;
    const release = this.release();
    const reason = this.requiresPublishReason() ? this.reason().trim() : null;
    const manufacturer = this.needsManufacturer() ? { name: this.company().trim(), contact: this.contact().trim() } : null;
    let failureText = 'Failed to publish the SBOM';
    const saved: Observable<unknown> = manufacturer
      ? changeSender.saveManufacturerIfReleaseUnchanged(
        () => this.api.saveManufacturer(project, manufacturer).pipe(tap({ next: onManufacturerSaved, error: () => (failureText = 'Failed to save the manufacturer') })),
        reloadAndShow(),
      )
      : of(null);
    this.publishError.set(null);
    runWhileSaving(saved.pipe(switchMap(() => publishOrCheckPublished(this.api, changeSender, release, { reason, commit: release.commit })))).pipe(
      takeUntilDestroyed(this.destroyRef),
    ).subscribe({
      next: (published) => {
        this.visible.set(false);
        this.published.emit(published);
      },
      error: (error: unknown) => {
        const isChanged = isReleaseChangedMeanwhile(error);
        this.publishError.set(isChanged ? releaseChangedText : apiErrorMessage(error, failureText));
        if (!isChanged) return;
        changeSender.markNewestPublishableStateAsShown();
        this.lastPublishedChanges.reload();
      },
    });
  }
}
