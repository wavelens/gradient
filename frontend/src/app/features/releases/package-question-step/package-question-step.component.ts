/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { NgTemplateOutlet } from '@angular/common';
import { ChangeDetectionStrategy, Component, ElementRef, Injector, afterNextRender, booleanAttribute, computed, effect, inject, input, linkedSignal, model, output, signal, untracked, viewChild } from '@angular/core';
import { rxResource } from '@angular/core/rxjs-interop';
import { FormsModule } from '@angular/forms';
import { map } from 'rxjs';
import type { ManufacturerResponse, OpenQuestion, ProjectLicense, ProjectLockFileParser, ReleaseSummary, ReleaseVersion, SbomPackageDetails } from '@core/models';
import { apiErrorMessage } from '@core/services/api.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { getEntryPointShortName } from '@features/tasks/task-detail/entry-point-groups';
import { ButtonComponent, CheckboxComponent, FormFieldComponent, InputDirective, ScrollRegionDirective, SelectComponent } from '@gradient/ui/ui';
import { MANAGED_ITEM_DISABLED_REASON, ManagedDisableDirective } from '@shared/access';
import { FileChooserComponent, OwnLicenseForm } from '@shared/forms';
import { LockFileColumnMeaningChooser, type ShownLockFile } from '@shared/lock-file-column-meaning-chooser/lock-file-column-meaning-chooser.component';
import { rememberSaveUntilLoaded } from '@shared/spdx-license-search-box/remember-save-until-loaded';
import { toDisplayFilePath, toDisplayFilePaths } from '@shared/text';
import { SpdxLicenseSearchBox } from '@shared/spdx-license-search-box/spdx-license-search-box.component';
import { LabelHelpComponent } from '@shared/ui';
import { packageFieldLabels } from '../release-sbom-page/answer-package-descriptions';
import { getReleaseScopeText } from '../release-sbom-page/answer-scope';
import { type OpenQuestionWithNonSpdxNamesAndSameShortPaths, productPackageId } from '../release-sbom-page/open-sbom-questions-by-kind';
import { AnswerOptionRow } from './answer-option-row.component';
import { ManualPackageList } from './manual-package-list.component';
import { OtherReleasesChoiceComponent } from './other-releases-choice.component';
import { PackageDetails } from './package-details.component';
import { type QuestionChoice, formatEarlierLibraryAnswer, formatFoundPlace, formatSbomPreview, getOpenQuestionChoices, parseSuggestedPackages, plainStatementChoices, sharedOpenQuestionChoices } from './question-choices';
import { type ChoiceId, type QuestionDraft, collectUniqueLibraryNames, getSaveError, maxUploadBytes, uncheckedPackageIds } from './question-draft';
import { ReaderFileStep } from './reader-file-step.component';
import { RemainingSourceFiles } from './remaining-source-files.component';
import { findLockFileReaderForFileName } from './submit-question-answer';

const packagesAtPathEnd = 2;
const listedPackages = 5;
let stepCount = 0;

@Component({
  selector: 'app-package-question-step',
  imports: [
    AnswerOptionRow, ButtonComponent, CheckboxComponent, FileChooserComponent, FormFieldComponent, FormsModule, InputDirective, LabelHelpComponent, LockFileColumnMeaningChooser, ManagedDisableDirective, ManualPackageList,
    NgTemplateOutlet, OtherReleasesChoiceComponent, OwnLicenseForm, PackageDetails, ReaderFileStep, RemainingSourceFiles, ScrollRegionDirective, SelectComponent, SpdxLicenseSearchBox,
  ],
  templateUrl: './package-question-step.component.html',
  styleUrl: './package-question-step.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class PackageQuestionStep {
  private readonly api = inject(SbomApiService);
  private readonly injector = inject(Injector);

  readonly project = input.required<string>();
  readonly task = input.required<string>();
  readonly release = input.required<string>();
  readonly evaluation = input<string | null>(null);
  readonly question = input.required<OpenQuestionWithNonSpdxNamesAndSameShortPaths>();
  readonly heading = input.required<string>();
  readonly nameOf = input.required<(id: string) => string>();
  readonly packageNameWithVersion = input.required<(id: string) => string>();
  readonly canEdit = input(false, { transform: booleanAttribute });

  readonly manufacturer = input<ManufacturerResponse | null>(null);
  readonly customLicenses = input<ProjectLicense[]>([]);
  readonly readers = input<ProjectLockFileParser[]>([]);
  readonly otherReleases = input<ReleaseSummary[]>([]);
  readonly releasesByVersion = input<ReleaseVersion[]>([]);
  readonly sameAnswerFor = input<OpenQuestion[] | null>(null);
  readonly saving = input(false, { transform: booleanAttribute });
  readonly error = input<string | null>(null);
  readonly isLast = input(false, { transform: booleanAttribute });
  readonly draft = model.required<QuestionDraft>();
  readonly save = output<void>();
  readonly skip = output<void>();
  readonly readAgain = output<void>();

  protected readonly group = `package-question-step-${stepCount++}`;
  protected readonly fieldLabels = packageFieldLabels;
  protected readonly managedReason = MANAGED_ITEM_DISABLED_REASON;
  protected readonly attempted = signal(false);
  protected readonly pathOpen = signal(false);
  private readonly headingElement = viewChild.required<ElementRef<HTMLElement>>('headingElement');
  private readonly columnChooser = viewChild(LockFileColumnMeaningChooser);
  private readonly fileChooser = viewChild(FileChooserComponent);

  private readonly questionPlace = computed(() => {
    const { package: id, field, question } = this.question();
    return JSON.stringify([id, field, question, this.sameAnswerFor()?.length]);
  });

  protected readonly details = rxResource({
    params: () => {
      const id = this.question().package;
      return id === productPackageId || this.sameAnswerFor() ? undefined : { release: this.release(), id, evaluation: this.evaluation() };
    },
    stream: ({ params }) => this.api.getReleasePackage(params.release, params.id),
  });
  protected readonly shownDetails = linkedSignal<{ id: string; loaded: SbomPackageDetails | null }, SbomPackageDetails | null>({
    source: () => ({ id: this.question().package, loaded: this.details.hasValue() ? this.details.value() : null }),
    computation: ({ id, loaded }, previous) => loaded ?? (previous?.value?.id === id && !this.sameAnswerFor() ? previous.value : null),
  });

  protected readonly registryPage = computed(() => (this.question().kind.type === 'missing_creator' ? this.shownDetails()?.registry_page : null));

  protected readonly otherPackages = rxResource({
    params: () => {
      const evaluation = this.evaluation();
      return this.canEdit() && evaluation && this.draft().choice === 'package_of' ? { project: this.project(), task: this.task(), evaluation } : undefined;
    },
    stream: ({ params }) =>
      this.api
        .loadAllEntryPoints(params.project, params.task, params.evaluation)
        .pipe(map((entries) => entries.map(({ eval: name }) => ({ value: name, label: getEntryPointShortName(name) })))),
  });

  private readonly unsavedSbomSummary = rxResource({
    params: computed(() => {
      const { choice, file } = this.draft();
      return this.canEdit() && choice === 'upload_sbom' && file && file.size <= maxUploadBytes ? file : undefined;
    }),
    stream: ({ params }) => this.api.previewSbomFile(this.release(), params),
  });
  protected readonly chosenSbomSummary = computed(() => {
    if (this.unsavedSbomSummary.isLoading()) return 'Reading the file';
    return this.unsavedSbomSummary.hasValue() ? formatSbomPreview(this.unsavedSbomSummary.value()) : null;
  });
  private readonly sbomReadErrorText = computed(() => {
    const error = this.unsavedSbomSummary.error();
    return error ? apiErrorMessage(error, 'Failed to read the file') : null;
  });

  protected readonly choices = computed<QuestionChoice[]>(() => {
    const selected = this.sameAnswerFor();
    return selected ? sharedOpenQuestionChoices(selected) : getOpenQuestionChoices(this.question());
  });
  protected readonly manufacturerAccess = computed(() => ({ managed: !!this.manufacturer()?.managed, canEdit: this.canEdit(), canTrigger: false }));
  protected readonly manufacturerForDisplay = computed(() => {
    const manufacturer = this.manufacturer();
    if (!manufacturer?.managed) return this.draft();
    return { company: manufacturer.name ?? '', contact: manufacturer.contact ?? '', securityContact: manufacturer.security_contact ?? '' };
  });
  protected readonly onlyChoice = computed(() => {
    const [first, ...others] = this.choices();
    return first && !others.length && !plainStatementChoices.includes(first.choice) ? first.choice : null;
  });

  protected readonly path = computed(() => {
    const ids = this.shownDetails()?.path_from_product ?? [];
    const names = ids.map(this.nameOf());
    const hidden = names.length - packagesAtPathEnd - 1;
    if (hidden < 1 || this.pathOpen()) return { start: names, hidden: 0, end: [] };
    return { start: names.slice(0, 1), hidden, end: names.slice(-packagesAtPathEnd) };
  });

  protected readonly fileName = computed(() => this.question().file?.split('/').pop() || 'license file');
  protected readonly uncheckedPackages = computed(() => uncheckedPackageIds(this.question(), this.draft()));
  protected readonly packageName = computed(() => this.nameOf()(this.question().package));
  protected readonly namesOfSharedQuestion = computed(() => this.listPackageNames(this.question().other_package_ids));
  protected readonly selectedNames = computed(() => this.listPackageNames([...new Set(this.sameAnswerFor()?.map(({ package: id }) => id))]));
  protected readonly missingNames = computed(() => this.question().missing_dependency_names.join(', '));
  protected readonly failedReaderText = computed(() => {
    const { kind } = this.question();
    return kind.type === 'failed_lock_file' ? kind.error : null;
  });
  protected readonly libraries = computed(() => collectUniqueLibraryNames(this.sameAnswerFor() ?? [this.question()]));
  protected readonly unreadableLibraries = computed(() =>
    (this.sameAnswerFor() ?? [this.question()]).flatMap(({ kind }) => (kind.type === 'static_libraries_linked' ? kind.unreadable_libraries : [])));
  protected readonly packagesDifferInLibraries = computed(() => (this.sameAnswerFor() ?? []).some((question) => collectUniqueLibraryNames([question]).length < this.libraries().length));
  protected readonly earlierAnswerLines = computed(() => {
    const selected = this.sameAnswerFor();
    if (!selected && this.choices().some(({ choice }) => choice.startsWith('suggestion:'))) return [];
    const idsByAnswer = new Map<string, string[]>();
    for (const question of selected ?? [this.question()]) {
      const answer = formatEarlierLibraryAnswer(question);
      if (answer) idsByAnswer.set(answer, [...(idsByAnswer.get(answer) ?? []), question.package]);
    }
    return [...idsByAnswer].map(([answer, ids]) => `Your earlier answer${selected ? ` for ${this.listPackageNames(ids)}` : ''}: ${answer}`);
  });
  protected readonly remainingFiles = computed(() => {
    const { kind } = this.question();
    return kind.type === 'remaining_source_folder_files' ? kind : null;
  }, { equal: (before, after) => JSON.stringify(before) === JSON.stringify(after) });
  protected readonly isNotDelivered = computed(() => this.question().kind.type === 'required_software_not_delivered');
  protected readonly isChecksum = computed(() => this.question().kind.type === 'checksum_unavailable');
  protected readonly licenseFiles = computed(() => (this.question().kind.type === 'missing_license' ? (this.shownDetails()?.license_files ?? []) : []));
  protected readonly licenseFilePaths = computed(() => toDisplayFilePaths(this.licenseFiles().map(({ path }) => path)));
  protected readonly toDisplayFilePath = toDisplayFilePath;
  protected readonly formatFoundPlace = formatFoundPlace;
  protected readonly shownFilePath = computed(() => {
    const { file } = this.question();
    return this.licenseFiles().some(({ path }) => path === file) ? null : file;
  });
  protected readonly releasesToOffer = computed(() => {
    const { package: id, field } = this.question();
    const canCopy = field === 'added_packages' || (id === productPackageId && field === 'license');
    return canCopy && !this.sameAnswerFor() ? this.otherReleases() : [];
  });

  protected readonly releaseScopeText = computed(() => {
    const { otherReleases } = this.draft();
    const releases = { release: this.release(), releasesByVersion: this.releasesByVersion() };
    const texts = (this.sameAnswerFor() ?? [this.question()]).map(({ release_scope: scope }) => getReleaseScopeText(scope, releases, otherReleases));
    return [...new Set(texts)].join(', ');
  });

  protected readonly shownFile = computed<ShownLockFile>(
    () => ({ release: this.release(), package: this.question().package, path: this.question().file ?? '' }),
    { equal: (before, after) => JSON.stringify(before) === JSON.stringify(after) },
  );
  protected readonly reader = computed(() => findLockFileReaderForFileName(this.readers(), this.draft().filePattern, this.packageName()));

  private readonly missingInput = computed(() => {
    const draft = this.draft();
    const reader = this.reader();
    const missing = getSaveError(this.question(), draft, this.manufacturer());
    if (missing || (draft.choice !== 'choose_columns' && draft.choice !== 'upload_reader')) return missing;
    if (reader && reader.id !== draft.changedReader && (reader.pname || !draft.onlyInPackage)) {
      return reader.pname ? 'Change that reader' : `Change that reader or tick Only in ${this.packageName()}`;
    }
    return draft.choice === 'choose_columns' ? (this.columnChooser()?.saveError() ?? null) : null;
  });
  protected readonly shownError = computed(() => (this.attempted() ? this.missingInput() : null) ?? this.error() ?? this.sbomReadErrorText());

  protected readonly saveWait = rememberSaveUntilLoaded({
    licenses: () => {
      const { choice, license, packages } = this.draft();
      if (choice === 'license') return [license];
      return choice === 'packages' ? packages.map((entry) => entry.license) : [];
    },
    input: () => [this.questionPlace(), this.draft()],
    save: () => this.trySave(),
  });

  constructor() {
    effect(() => {
      this.questionPlace();
      untracked(() => {
        this.attempted.set(false);
        this.pathOpen.set(false);
      });
    });
  }

  focusHeading(): void {
    this.headingElement().nativeElement.focus();
  }

  protected change(changes: Partial<QuestionDraft>): void {
    this.draft.update((draft) => {
      const hasOtherLicense = 'choice' in changes || (changes.typedLicense ?? draft.typedLicense).trim() !== draft.typedLicense.trim();
      const licenses = hasOtherLicense ? this.question().other_package_licenses_by_id : undefined;
      const manualPackageTicks = Object.fromEntries(Object.entries(draft.manualPackageTicks).filter(([id, isTicked]) => !isTicked || !licenses?.[id]));
      return { ...draft, manualPackageTicks, ...changes };
    });
  }

  protected choose(choice: ChoiceId): void {
    const draft = this.draft();
    const [suggestion] = this.question().suggestions;
    const packages = choice === 'packages' && !draft.packages.length && suggestion ? parseSuggestedPackages(suggestion) : draft.packages;
    const files = this.licenseFiles();
    const ownLicense = choice === 'own_license' && !this.sameAnswerFor() && {
      licenseName: draft.licenseName || (this.question().non_spdx_license_names?.[0].value ?? ''),
      licenseText: draft.licenseText || (files.length === 1 ? files[0].text : ''),
    };
    this.attempted.set(false);
    this.change({ choice, packages, ...ownLicense });
  }

  protected switchToProgramUpload(): void {
    this.choose('upload_reader');
    afterNextRender(() => this.fileChooser()?.focus(), { injector: this.injector });
  }

  protected changeReader({ id, settings }: ProjectLockFileParser): void {
    this.change({ changedReader: id, columns: settings ?? this.draft().columns });
  }

  protected lookedUpLicenseSuffix(id: string): string {
    const license = this.question().other_package_licenses_by_id?.[id];
    return license ? `. Looked-up license: ${license}` : '';
  }

  protected setManualPackageTick(id: string, isTicked: boolean): void {
    this.change({ manualPackageTicks: { ...this.draft().manualPackageTicks, [id]: isTicked } });
  }

  protected libraryCheckboxText(library: string): string {
    return this.unreadableLibraries().includes(library) ? `${library} (could not be read)` : library;
  }

  protected toggle(library: string, isTicked: boolean): void {
    const others = this.draft().checkedLibraryNames.filter((other) => other !== library);
    this.change({ checkedLibraryNames: isTicked ? [...others, library] : others });
  }

  protected trySave(): void {
    this.attempted.set(true);
    if (this.missingInput() || this.saving() || this.saveWait.saveWaitsForLicenseLists()) return;
    this.save.emit();
  }

  private listPackageNames(ids: readonly string[]): string {
    const names = ids.slice(0, listedPackages).map(this.packageNameWithVersion());
    if (ids.length > listedPackages) names.push(`${ids.length - listedPackages} more`);
    return new Intl.ListFormat('en-GB', { type: 'conjunction' }).format(names);
  }
}
