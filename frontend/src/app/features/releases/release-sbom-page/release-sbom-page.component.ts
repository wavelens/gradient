/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, ElementRef, Injector, afterNextRender, computed, effect, inject, linkedSignal, signal, untracked, viewChild } from '@angular/core';
import { NgTemplateOutlet } from '@angular/common';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute, type ParamMap, Router, RouterLink } from '@angular/router';
import { Observable, Subject, Subscription, auditTime, catchError, concatMap, debounceTime, defer, filter, finalize, forkJoin, from, interval, map, of, switchMap, take, tap, throwError } from 'rxjs';
import { type LicenseExpressionCount, type ManufacturerResponse, type OpenQuestion, type ProductResponse, type ProjectLicense, type ProjectLockFileParser, type PublishedSbom, type ReleaseSbomResponse, type ReleaseSummary, type SaveAnswersResponse, isProjectLockFileParser } from '@core/models';
import { injectTaskAccessData } from '@core/resolvers/inject-access';
import { apiPath } from '@core/services/api-path';
import { ApiError, apiErrorMessage } from '@core/services/api.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { type LiveEvent, LiveService, createResyncOnLiveSocketReconnectCallback } from '@core/services/live.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { ButtonComponent, EmptyStateComponent, LoadStateComponent, type MenuItem, MessageBannerComponent, PageLayoutComponent, TabSwitchComponent } from '@gradient/ui/ui';
import type { CreateReleaseInput } from '@shared/evaluation';
import { unsavedChanges } from '@shared/forms';
import { gitHostLabel, knownGitHostType, repositoryHost } from '@shared/git';
import { reloadOneAtATime } from '@shared/paging';
import { type ReleaseStateTexts, getReleaseStateDisplay, isReadyReleaseWithUnknownPackage, newQuestionsSinceSbomText, storePathWithoutPackageText } from '@shared/releases';
import { links } from '@shared/routing';
import { joinNamesWithMoreCount, plural } from '@shared/text';
import { LabelHelpComponent, ListDetailLayoutComponent, StatusBadgeComponent, UpdatesStoppedWarningComponent } from '@shared/ui';
import { CreateReleaseDialogComponent } from '../create-release-dialog/create-release-dialog.component';
import { PackageQuestionStep } from '../package-question-step/package-question-step.component';
import { formatNoCommonAnswerText, getInitialCheckedLibraries, getOpenQuestionChoices, sharedOpenQuestionChoices } from '../package-question-step/question-choices';
import { type QuestionDraft, createInitialValuesFromFirstSuggestion, saveAnswersFromQuestion, uncheckedPackageIds } from '../package-question-step/question-draft';
import { type SentAnswerResult, buildSavedAnswerResult, submitQuestionAnswer } from '../package-question-step/submit-question-answer';
import { ReleaseActionsMenuComponent } from '../release-actions-menu/release-actions-menu.component';
import { ReleaseFixActionsComponent } from '../release-fix-actions.component';
import { type ReleaseUserPermissions, listReleaseStateNotes } from '../release-state-actions';
import { ReleaseStatusDescriptionComponent } from '../release-status-description/release-status-description.component';
import { buildTaskTriggerAccess } from '../tag-builds';
import { AllPackagesComponent } from './all-packages/all-packages.component';
import { fillFreeLicenseParts } from './all-packages/license-parts';
import { type PackageUnknownOrMissingFilter, packageRowMatchCheckByFilter } from './all-packages/packages-missing-references';
import { AnswerHistoryDialog } from './answer-history/answer-history-dialog.component';
import { GroupSuggestionsDialogComponent } from './group-suggestions-dialog.component';
import { findSavedValueForClosedQuestion } from './merge-save-reply';
import { OpenQuestionListComponent } from './open-question-list.component';
import { type OpenQuestionGroupKind, type OpenQuestionId, type PublicPackageField, type PublicPackageValues, addFoundLicenseAndCreatorSuggestions, fillSameFilePathsForOpenQuestions, getPublicPackageField, getQuestionGroupKind, getQuestionKey, groupAnswerNouns, groupOpenQuestionsByKind, isLockFileReadingRestarted, moveLicenseNameToField, packageAnswerHeading, productPackageId, questionHeading, readPackageIdFromQuestionKey, removeCollapsedKind } from './open-sbom-questions-by-kind';
import type { UnsavedValueDraft } from './package-values/value-change-question';
import { ReleaseSbomPublishDialog } from './publish-dialog/release-sbom-publish-dialog.component';
import { PublishedVersionsComponent } from './published-versions/published-versions.component';
import { readReleaseLookupResults, saveReleaseLookupResults } from './public-package-lookup-session-storage';
import { type BuildQuestions, createQuestionKeyMapper, packagesNotTickedInOlderBuild } from './questions-of-newer-build';
import { type ReleaseAnswerContext, isReleaseChangedMeanwhile, needsReloadAfterRefusedChange, undoErrorText } from './release-answer-context';
import { ReleaseSbomProgressBars } from './release-sbom-progress-bars.component';
import { ReleaseSbomUnreadLockFilesNoticeComponent } from './release-sbom-unread-lock-files-notice.component';
import { versionTextOf } from './row-version-text';
import { SbomChangeSender } from './sbom-change-sender';
import { SbomDownloadMenuComponent } from './sbom-download-menu.component';

interface ProjectSettings {
  manufacturer: ManufacturerResponse;
  licenses: ProjectLicense[];
  readers: ProjectLockFileParser[];
}

interface LoadedRelease {
  request: number;
  product: ProductResponse;
  release: ReleaseSummary;
  page: ReleaseSbomResponse;
  settings: ProjectSettings | null;
}

interface OpenedQuestion {
  question: OpenQuestion;
  several: { kind: OpenQuestionGroupKind; questions: OpenQuestion[] } | null;
}

interface StoredDraft {
  keys: readonly string[];
  draft: QuestionDraft;
  suggestion: string | null;
}

interface PublicPackageValuesWithEvaluation extends PublicPackageValues {
  evaluation: string | null | undefined;
}

type SbomTabName = 'to-fix' | 'all-packages' | 'published-versions';

const pauseBetweenReloadsInMilliseconds = 300;
const pauseBeforeQuestionCountCheckInMilliseconds = 1000;
const pauseBetweenUnreadLockFileReloadsInMilliseconds = 60_000;
const maxUnreadLockFileReloads = 10;
const savedAnswerRecountDelayInMilliseconds = 10_000;
const packagesPerLookup = 1000;
const severalQuestionsPrefix = 'several:';
const conflictText = 'Another person or a newer build changed this question. Check your answer and save again.';

@Component({
  selector: 'app-release-sbom-page',
  imports: [
    AllPackagesComponent, AnswerHistoryDialog, ButtonComponent, CreateReleaseDialogComponent, EmptyStateComponent, FormsModule, GroupSuggestionsDialogComponent, LabelHelpComponent, ListDetailLayoutComponent, LoadStateComponent, MessageBannerComponent, NgTemplateOutlet, OpenQuestionListComponent,
    PackageQuestionStep, PageLayoutComponent, PublishedVersionsComponent, ReleaseActionsMenuComponent, ReleaseFixActionsComponent, ReleaseSbomProgressBars, ReleaseSbomPublishDialog, ReleaseSbomUnreadLockFilesNoticeComponent, ReleaseStatusDescriptionComponent, RouterLink, SbomDownloadMenuComponent, StatusBadgeComponent, TabSwitchComponent, UpdatesStoppedWarningComponent,
  ],
  templateUrl: './release-sbom-page.component.html',
  styleUrl: './release-sbom-page.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ReleaseSbomPageComponent {
  private readonly api = inject(SbomApiService);
  private readonly crumbs = inject(BreadcrumbsService);
  private readonly destroyRef = inject(DestroyRef);
  private readonly injector = inject(Injector);
  private readonly live = inject(LiveService);
  private readonly notify = inject(NotifyService);
  private readonly router = inject(Router);
  private readonly accessData = injectTaskAccessData();

  protected readonly links = links;
  protected readonly ids = readReleaseIds(inject(ActivatedRoute).snapshot.paramMap);
  private readonly changeSender = new SbomChangeSender(this.api, this.ids.release);
  protected readonly canEdit = computed(() => this.accessData()?.task.permissions.includes('editProducts') ?? false);
  protected readonly canChooseCache = computed(() => this.accessData()?.task.permissions.includes('manageProjectSettings') ?? false);
  protected readonly gitHostName = computed(() => {
    const host = repositoryHost(this.accessData()?.task.repository ?? '');
    const type = host === 'github.com' ? 'github' : knownGitHostType(host ?? '');
    return type ? gitHostLabel(type) : (host ?? 'Git host');
  });
  protected readonly access = computed<ReleaseUserPermissions>(() => ({ canEditProducts: this.canEdit(), triggers: buildTaskTriggerAccess(this.accessData()?.task) }));

  protected readonly loadError = signal<unknown>(null);
  protected readonly loaded = signal<LoadedRelease | null>(null);
  protected readonly settings = signal<ProjectSettings | null>(null);
  private readonly liveUpdatesEnded = signal(false);
  protected readonly createInput = signal<CreateReleaseInput | null>(null);
  protected readonly showsQuestion = signal(false);
  protected readonly selectedTab = signal<SbomTabName | null>(null);
  protected readonly selectedPackageId = signal<string | null>(null);
  protected readonly packageKindFilter = signal<PackageUnknownOrMissingFilter>('all');
  protected readonly unknownDependencyPackageCount = computed(() => this.countPackagesMatchingFilter('unknown_dependencies'));
  protected readonly noCpeOrRegistryAddressPackageCount = computed(() => this.countPackagesMatchingFilter('no_cpe_or_registry_address'));
  protected readonly plural = plural;
  private readonly unsavedValueDrafts = signal<ReadonlyMap<string, UnsavedValueDraft>>(new Map());
  protected readonly selected = signal<ReadonlySet<string>>(new Set());
  protected readonly readAgainKeys = computed<ReadonlySet<string>>(() => {
    const { page } = this.loaded() ?? {};
    return new Set(page ? this.questions().filter((question) => isLockFileReadingRestarted(page, question)).map(getQuestionKey) : []);
  });
  protected readonly collapsedGroupKinds = signal<ReadonlySet<OpenQuestionGroupKind>>(new Set());
  protected readonly saving = signal(false);
  protected readonly note = signal<string | null>(null);
  protected readonly lookingUp = signal(false);
  protected readonly suggestionKind = signal<OpenQuestionGroupKind | null>(null);
  protected readonly suggestionError = signal<string | null>(null);
  private readonly opened = signal<OpenedQuestion | null>(null);
  private readonly drafts = signal<ReadonlyMap<string, StoredDraft>>(new Map());
  private readonly removedAnsweredQuestionKeys = signal<ReadonlySet<string>>(new Set());
  private readonly saveError = signal<{ key: string; text: () => string | null } | null>(null);
  private readonly packageLicenseAndCreatorById = signal<ReadonlyMap<string, PublicPackageValuesWithEvaluation>>(new Map());
  protected readonly licenseLookupOutageText = signal('');
  private readonly step = viewChild(PackageQuestionStep);
  protected readonly list = viewChild(OpenQuestionListComponent);
  private readonly answerHistory = viewChild(AnswerHistoryDialog);
  protected readonly allPackages = viewChild(AllPackagesComponent);
  protected readonly actionsMenu = viewChild(ReleaseActionsMenuComponent);
  private readonly doneMessage = viewChild<string, ElementRef<HTMLElement>>('doneMessage', { read: ElementRef });
  private readonly reload = new Subject<void>();
  private readonly checkSummary = new Subject<void>();
  private ownAnswerEventUntil = 0;
  private requestCount = 0;
  private shownRequest = 0;
  private lastNoPageRequestNumber = 0;
  private runningRequests = 0;
  private lastLoadedBuildOpenQuestions: BuildQuestions | null = null;
  private liveSubscription = new Subscription();

  protected readonly breadcrumb = computed(() => {
    const { project, task } = this.ids;
    return this.crumbs.task(project, task, { label: 'Releases', link: links.releases(project, task) }, { label: this.releaseName() });
  });
  protected readonly releaseName = computed(() => {
    const { product, release } = this.loaded() ?? {};
    return product && release ? `${product.name} ${release.version ?? '(next release)'}` : 'Release';
  });
  protected readonly release = computed(() => {
    const { release, page } = this.loaded() ?? {};
    return release && page ? { ...release, state: page.state } : null;
  });
  protected readonly isReady = computed(() => this.release()?.state.type === 'ready');
  private readonly unreadLockFilesText = computed(() => (this.isReady() ? this.loaded()!.page.unread_lock_files.join('\n') : ''));
  protected readonly hasUnreadLockFiles = computed(() => !!this.unreadLockFilesText());
  protected readonly emptyFixTabPanel = computed(() => {
    if (this.hasUnreadLockFiles()) return { icon: 'hourglass_empty', title: 'Nothing to fix so far', message: 'Packages from unread lock files can still be missing.' };
    if (isReadyReleaseWithUnknownPackage(this.release()!.state)) return { icon: 'info', title: 'Incomplete SBOM', message: `${storePathWithoutPackageText}.` };
    if (this.unknownDependencyPackageCount()) return { icon: 'check_circle', title: 'Nothing to fix', message: 'All questions are answered.' };
    return { icon: 'check_circle', title: 'Nothing is missing', message: 'The SBOM is complete.' };
  });
  private readonly unreadLockFileReloadStartCount = signal(0);
  private readonly unreadLockFileReloadsEnded = linkedSignal({
    source: () => [this.unreadLockFilesText(), this.unreadLockFileReloadStartCount()],
    computation: () => false,
  });
  protected readonly updatesStoppedReason = computed(() => {
    if (this.liveUpdatesEnded()) return 'The server closed the live connection.';
    return this.unreadLockFileReloadsEnded() ? 'The server has not read all lock files yet.' : null;
  });
  protected readonly visibleTab = computed<SbomTabName | null>(() => {
    if (this.isReady()) return this.selectedTab();
    if (this.allPackages()?.hasOpenDialog()) return 'all-packages';
    return this.release()?.published ? 'published-versions' : null;
  });
  protected readonly lastReadyPage = linkedSignal<ReleaseSbomResponse | null, ReleaseSbomResponse | null>({
    source: () => this.loaded()?.page ?? null,
    computation: (page, previous) => (page && page.state.type !== 'ready' ? (previous?.value ?? page) : page),
  });
  protected readonly status = computed((): ReleaseStateTexts => getReleaseStateDisplay(this.release()!, this.loaded()!.product));
  protected readonly createdBySubtitle = computed(() => {
    const creator = this.release()?.created_by || this.release()?.created_by_key;
    return creator ? `Created by ${creator}` : undefined;
  });
  protected readonly newQuestionsSinceSbomText = computed(() => (this.loaded()!.page.packages_being_read ? null : newQuestionsSinceSbomText(this.release()!)));
  protected readonly hasStateNotes = computed(() => listReleaseStateNotes(this.release()!, this.loaded()!.product).length > 0);
  protected readonly packagesStillReading = computed(() => !this.isReady() && !this.hasStateNotes() && !this.visibleTab());
  protected readonly unchangedReleaseMenuEntries = computed<MenuItem[]>(() => {
    const { project, task, product } = this.ids;
    return [{ label: 'Product settings', icon: 'settings', routerLink: links.productSettings(project, task, product) }, ...(this.answerHistory()?.changeMenuEntries() ?? [])];
  });

  protected readonly packages = computed(() => new Map((this.loaded()?.page.packages ?? []).map((row) => [row.id, row])));
  protected readonly nameOf = computed(() => {
    const product = this.loaded()?.product.name ?? '';
    const packages = this.packages();
    return (id: string) => (id === productPackageId ? product : (packages.get(id)?.name ?? (id.replace(/^\w+:/, '').replace(/(.)@[^@]*$/, '$1') || id)));
  });
  protected readonly versionOf = computed(() => versionTextOf([...this.packages().values()]));

  protected readonly barColorLicenses = linkedSignal<readonly LicenseExpressionCount[], readonly (string | null)[]>({
    source: () => this.loaded()?.page.licenses ?? [],
    computation: (licenses, previous) => fillFreeLicenseParts(previous?.value ?? [], licenses),
  });

  private readonly licenseLookupHost = computed(() => this.loaded()?.page.license_lookup_host);
  private readonly releaseStateKey = computed(() => {
    const { change_key: changeKey } = this.loaded()?.page ?? {};
    return changeKey ? JSON.stringify([changeKey, this.licenseLookupHost()]) : null;
  });

  private readonly serverQuestions = computed(() => fillSameFilePathsForOpenQuestions(this.loaded()?.page.questions ?? []).map(moveLicenseNameToField));
  protected readonly questions = computed<OpenQuestion[]>(() => addFoundLicenseAndCreatorSuggestions(this.serverQuestions(), this.packageLicenseAndCreatorById(), this.licenseLookupHost() ?? ''));
  protected readonly groups = computed(() => groupOpenQuestionsByKind(this.questions()));
  protected readonly phoneBackLabel = computed(() => {
    if (this.visibleTab() === 'all-packages') return this.allPackages()?.backLabel();
    return this.visibleTab() === 'to-fix' && this.questions().length && this.showsQuestion() ? 'All questions' : undefined;
  });
  protected readonly showGroupToggleButton = computed(() => this.visibleTab() === 'to-fix' && this.groups().length > 1);
  private readonly orderedQuestions = computed(() => new Map(this.groups().flatMap(({ questions }) => questions.map((question) => [getQuestionKey(question), question] as const))));

  protected readonly several = computed(() => {
    const { several } = this.opened() ?? {};
    if (!several) return null;
    const open = several.questions.flatMap((question) => this.orderedQuestions().get(getQuestionKey(question)) ?? []);
    return { kind: several.kind, questions: open.length ? open : several.questions };
  });
  protected readonly question = computed<OpenQuestion | null>(() => {
    const opened = this.opened();
    if (!opened) return null;
    if (opened.several) return { ...opened.question, suggestions: [], other_package_ids: [], same_license_file: [] };
    return this.orderedQuestions().get(getQuestionKey(opened.question)) ?? opened.question;
  });
  protected readonly shownKeys = computed(() => {
    const { question, several } = this.opened() ?? {};
    return several?.questions.map(getQuestionKey) ?? (question ? [getQuestionKey(question)] : []);
  });
  private readonly draftKey = computed(() => buildAnswerStorageKey(this.shownKeys(), !!this.opened()?.several));
  private readonly currentOpenQuestions = computed<BuildQuestions>(() => {
    const { page } = this.loaded() ?? {};
    return {
      evaluation: page?.evaluation ?? null,
      allPackagesRead: page?.state.type === 'ready' && !page.packages_being_read,
      packageIds: new Set(this.packages().keys()),
      questions: this.orderedQuestions(),
      nameOf: this.nameOf(),
      versionOf: this.versionOf(),
    };
  });
  protected readonly heading = computed(() => {
    const several = this.several();
    return several ? packageAnswerHeading(several.kind, several.questions) : questionHeading(this.question()!, this.packageNameWithVersion());
  });
  protected readonly packageNameWithVersion = computed(() => {
    const nameOf = this.nameOf();
    const names = [...this.packages().values()].map(({ name }) => name);
    return (id: string) => {
      const name = nameOf(id);
      return names.filter((other) => other === name).length > 1 ? `${name} ${this.versionOf()(id)}` : name;
    };
  });
  readonly draft = computed<QuestionDraft | null>(() => {
    const question = this.question();
    return question && this.draftOf(question, this.draftKey());
  });
  protected readonly errorOfQuestion = computed(() => {
    const error = this.saveError();
    return error?.key === this.draftKey() ? error.text() : null;
  });
  protected readonly isLast = computed(() => {
    const shown = new Set(this.shownKeys());
    return [...this.orderedQuestions().keys()].every((key) => shown.has(key) || this.readAgainKeys().has(key));
  });
  protected readonly otherReleases = computed(() =>
    (this.loaded()?.product.releases ?? []).filter(({ id, state }) => id !== this.ids.release && state.type === 'ready'),
  );

  protected readonly groupsWithLookupPackages = computed<ReadonlySet<OpenQuestionGroupKind>>(() => {
    const canLookUp = this.canEdit() && !!this.licenseLookupHost();
    return new Set(canLookUp ? this.questions().filter((question) => this.needsPublicPackageLookup(question)).map(getQuestionGroupKind) : []);
  });
  protected readonly withoutLicense = computed(() => this.openQuestionNames('license'));
  protected readonly packagesWithoutCreator = computed(() => this.openQuestionNames('creator'));
  protected readonly suggestionGroup = computed(() => this.groups().find(({ kind }) => kind === this.suggestionKind()) ?? null);

  protected readonly tabOptions = computed<{ label: string; value: SbomTabName }[]>(() => [
    { label: 'To fix', value: 'to-fix' },
    { label: 'All packages', value: 'all-packages' },
    ...(this.release()?.version ? [{ label: 'Published versions', value: 'published-versions' as const }] : []),
  ]);
  protected readonly answerContext = computed<ReleaseAnswerContext>(() => {
    const { project, task, release } = this.ids;
    const settings = this.settings();
    return {
      project, task, release,
      evaluation: this.loaded()?.page.evaluation ?? null,
      changeSender: this.changeSender,
      nameOf: this.nameOf(),
      canEdit: this.canEdit(),
      manufacturer: settings?.manufacturer ?? null,
      customLicenses: settings?.licenses ?? [],
      readers: settings?.readers ?? [],
      otherReleases: this.otherReleases(),
      releasesByVersion: this.loaded()?.page.releases_by_version ?? [],
      releaseScope: this.loaded()?.page.release_scope ?? { type: 'this_release_only' },
      saving: this.saving,
      unsavedValueDrafts: this.unsavedValueDrafts,
      runWhileSaving: (request) => defer(() => {
        const order = [...this.orderedQuestions().keys()];
        return this.runWhileSaving(request).pipe(tap({ error: () => this.openNextQuestionIfClosed(order) }));
      }),
      showAnswerSaved: (result, answered) => this.showAnswerSaved(result, answered),
      undoSavedAnswersAfterSave: ({ answer_group_id: id }) => this.undoSavedAnswersAfterSave(() => this.changeSender.undoAnswers(id), []),
      onLicenseCreated: (license) => this.settings.update((known) => known && { ...known, licenses: [...known.licenses, license] }),
      onManufacturerSaved: (manufacturer) => this.storeManufacturer(manufacturer),
      reloadAndShow: () => this.reloadAndShow(),
      reloadOnReleaseChange: () => this.reloadAfterReleaseChange(),
    };
  });

  private readonly unsaved = unsavedChanges(() => [...this.listUnsavedDrafts(), ...this.listUnsavedValueDrafts()], 'SBOM answers');

  constructor() {
    this.unsaved.mark();
    effect(() => {
      const [key] = this.shownKeys();
      untracked(() => {
        const group = this.groups().find(({ questions }) => questions.some((question) => getQuestionKey(question) === key));
        this.collapsedGroupKinds.update((kinds) => removeCollapsedKind(kinds, group?.kind));
      });
    });
    effect(() => {
      this.canEdit();
      untracked(() => this.load());
    });
    effect((onCleanup) => {
      this.unreadLockFileReloadStartCount();
      if (!this.unreadLockFilesText()) return;
      const timer = interval(pauseBetweenUnreadLockFileReloadsInMilliseconds)
        .pipe(filter(() => document.visibilityState === 'visible'), take(maxUnreadLockFileReloads))
        .subscribe({ next: () => this.reload.next(), complete: () => this.unreadLockFileReloadsEnded.set(true) });
      onCleanup(() => timer.unsubscribe());
    });
    effect(() => this.saveOpenQuestionLookupResults());
    this.reload.pipe(auditTime(pauseBetweenReloadsInMilliseconds), reloadOneAtATime(() => this.fetch()), takeUntilDestroyed()).subscribe((loaded) => this.showReloaded(loaded));
    this.checkSummary
      .pipe(debounceTime(pauseBeforeQuestionCountCheckInMilliseconds), switchMap(() => this.api.getRelease(this.ids.release).pipe(catchError(() => of(null)))), takeUntilDestroyed())
      .subscribe((release) => this.reloadIfSummaryChanged(release));
    this.followLiveUpdates();
  }

  canDeactivate(): boolean | Observable<boolean> {
    return this.unsaved.canLeave();
  }

  changeDraft(draft: QuestionDraft): void {
    const suggestion = suggestionOf(this.question()!, draft);
    this.drafts.update((drafts) => new Map(drafts).set(this.draftKey(), { keys: this.shownKeys(), draft, suggestion }));
  }

  leaveDeletedRelease(): void {
    const { project, task } = this.ids;
    this.drafts.set(new Map());
    this.unsavedValueDrafts.set(new Map());
    void this.router.navigateByUrl(links.releases(project, task));
  }

  protected load(): void {
    this.loadError.set(null);
    const loading = this.fetch();
    const request = this.requestCount;
    loading.pipe(takeUntilDestroyed(this.destroyRef)).subscribe({
      next: (loaded) => this.showReloaded(loaded),
      error: (error: unknown) => {
        if (request > this.shownRequest) this.loadError.set(error);
      },
    });
  }

  protected reloadAndFollowLiveUpdates(): void {
    this.unreadLockFileReloadStartCount.update((count) => count + 1);
    this.reload.next();
    this.followLiveUpdates();
  }

  protected storeChangedRelease(release: ReleaseSummary): void {
    const isOther = release.evaluation !== this.loaded()?.release.evaluation || release.state.type !== 'ready';
    this.loaded.update((loaded) => loaded && { ...loaded, release, page: isOther ? { ...loaded.page, state: release.state } : loaded.page });
    this.reloadAfterReleaseChange();
  }

  protected onPublishFinished(sbom: PublishedSbom): void {
    const { document_version, published_at, open_questions } = sbom;
    this.loaded.update((loaded) => loaded && { ...loaded, release: { ...loaded.release, published: { document_version, published_at, open_questions }, changed_since_published: false } });
    this.notify.success(`SBOM ${sbom.document_version} published`);
    this.selectedTab.set('published-versions');
    this.reloadAfterReleaseChange();
  }

  protected openPackagesForFilter(filter: PackageUnknownOrMissingFilter): void {
    this.selectedTab.set('all-packages');
    afterNextRender(() => this.allPackages()?.showAllForFilter(filter), { injector: this.injector });
  }

  protected openQuestion(question: OpenQuestion): void {
    this.note.set(null);
    this.show({ question, several: null });
  }

  protected openFirstQuestionOf(id: string): void {
    const question = [...this.orderedQuestions().values()].find((open) => open.package === id);
    this.selectedTab.set('to-fix');
    if (question) this.openQuestion(question);
  }

  protected answerSelected(kind: OpenQuestionGroupKind): void {
    const questions = this.groups().find((group) => group.kind === kind)?.questions.filter((question) => this.selected().has(getQuestionKey(question))) ?? [];
    if (!sharedOpenQuestionChoices(questions).length) return this.notify.notice(formatNoCommonAnswerText(questions));
    this.show({ question: questions[0], several: { kind, questions } });
  }

  protected goBackToList(): void {
    if (this.visibleTab() === 'all-packages') return this.allPackages()?.goBack();
    const [key] = this.shownKeys();
    this.showsQuestion.set(false);
    this.list()?.focusRow(key);
  }

  protected skip(): void {
    this.note.set(null);
    this.showNext([...this.orderedQuestions().keys()], this.shownKeys());
  }

  protected save(): void {
    const question = this.question()!;
    const several = this.several()?.questions;
    const key = this.draftKey();
    const keys = this.shownKeys();
    const order = [...this.orderedQuestions().keys()];
    const draft = this.draft()!;
    const settings = this.settings();
    const older = this.lastLoadedBuildOpenQuestions;
    this.saveError.set(null);
    this.note.set(null);
    const sent = submitQuestionAnswer(
      {
        api: this.api, sbomChangeSender: this.changeSender, project: this.ids.project, packageName: this.nameOf()(question.package), manufacturer: settings?.manufacturer ?? null, readers: settings?.readers ?? [],
        ...(several && { sameAnswerFor: several }),
        onLicenseCreated: (license) => this.useCreatedLicense(license, key, keys, draft),
        onManufacturerSaved: (manufacturer) => this.storeManufacturer(manufacturer),
      },
      question,
      draft,
    ).pipe(switchMap((result) => this.loadPageAfterSettingsChange(result, result.reply)));
    this.runWhileSaving(sent).subscribe({
      next: (result) => {
        const answered = several ?? [question];
        this.finishSave(result, answered, () => this.showOpenQuestions(answered));
        if (!this.destroyRef.destroyed && this.draftKey() === key) this.showNext(order, keys);
      },
      error: (error: unknown) => this.checkAfterFailure(error, older, several ?? [question], key, order),
    });
  }

  protected readAgain(): void {
    this.runWhileSaving(this.api.collectRelease(this.ids.release)).subscribe({
      next: (changed) => this.storeChangedRelease(changed),
      error: (error: unknown) => this.notify.failure('Failed to read the release again', error),
    });
  }

  protected lookUpPublicPackages(): void {
    const ids = [...new Set(this.questions().filter((question) => this.needsPublicPackageLookup(question)).map(({ package: id }) => id))];
    const evaluation = this.loaded()?.page.evaluation;
    const requests = Array.from({ length: Math.ceil(ids.length / packagesPerLookup) }, (_, index) => ids.slice(index * packagesPerLookup, (index + 1) * packagesPerLookup));
    this.lookingUp.set(true);
    this.licenseLookupOutageText.set('');
    let retryable = 0;
    from(requests)
      .pipe(
        concatMap((packages) => this.api.lookUpLicenses(this.ids.release, packages)),
        finalize(() => this.lookingUp.set(false)),
        takeUntilDestroyed(this.destroyRef),
      )
      .subscribe({
        next: (answers) => {
          const answered = answers.filter((answer) => !answer.retryable);
          retryable += answers.length - answered.length;
          this.packageLicenseAndCreatorById.update((known) => new Map([...known, ...answered.map((answer) => [answer.package, { ...answer, evaluation }] as const)]));
          this.moveDraftsToNewBuild();
          if (retryable) this.licenseLookupOutageText.set(`No answer from ${this.licenseLookupHost()} for ${retryable} ${retryable === 1 ? 'package' : 'packages'}. Try again.`);
        },
        error: (error: unknown) => this.notify.failure('Failed to look up public packages', error),
      });
  }

  protected openSuggestions(kind: OpenQuestionGroupKind): void {
    this.suggestionError.set(null);
    this.suggestionKind.set(kind);
  }

  protected acceptSuggestions(questions: OpenQuestion[]): void {
    const keys = questions.map(getQuestionKey);
    const noun = groupAnswerNouns[this.suggestionKind()!] ?? 'answer';
    const answers = questions.flatMap((question) => saveAnswersFromQuestion({ ...question, same_license_file: [] }, createInitialValuesFromFirstSuggestion(question)));
    this.suggestionError.set(null);
    this.answerContext().runWhileSaving(this.changeSender.saveAnswers({ answers })).subscribe({
      next: (reply) => {
        const order = [...this.orderedQuestions().keys()];
        const typed = [...this.drafts()].filter(([, stored]) => stored.keys.some((key) => keys.includes(key)));
        this.suggestionKind.set(null);
        this.finishSave(buildSavedAnswerResult(this.changeSender, reply, plural(questions.length, noun)), questions, () => {
          this.restoreDraftsAfterUndo(typed);
          this.showOpenQuestions(questions);
        });
        if (this.destroyRef.destroyed) return;
        const shown = this.shownKeys();
        if (shown.some((key) => keys.includes(key)) && shown.every((key) => keys.includes(key) || !this.orderedQuestions().has(key))) this.showNext(order, shown);
      },
      error: (error: unknown) => {
        const failureText = 'Failed to save the answers';
        if (this.destroyRef.destroyed) this.notify.failure(failureText, error);
        else this.suggestionError.set(isReleaseChangedMeanwhile(error) ? conflictText : apiErrorMessage(error, failureText));
      },
    });
  }

  private storeManufacturer(manufacturer: ManufacturerResponse): void {
    const known = this.settings();
    if (!known || JSON.stringify(known.manufacturer) === JSON.stringify(manufacturer)) return;
    this.settings.set({ ...known, manufacturer });
    this.lastNoPageRequestNumber = this.requestCount;
  }

  private reloadAfterReleaseChange(): void {
    this.lastNoPageRequestNumber = this.requestCount;
    this.reload.next();
  }

  private reloadAndShow(): Observable<unknown> {
    return defer(() => this.fetch()).pipe(tap((loaded) => this.applyLoaded(loaded)));
  }

  private reloadIfReleaseChangedBeforeSend(): Observable<unknown> {
    return this.shownRequest <= this.lastNoPageRequestNumber ? this.reloadAndShow() : of(null);
  }

  private loadPageAfterSettingsChange<T>(result: T, reply: SaveAnswersResponse | null): Observable<T> {
    if (reply) return of(result);
    this.lastNoPageRequestNumber = this.requestCount;
    return this.reloadAndShow().pipe(catchError(() => of(null)), map(() => result));
  }

  private fetch(): Observable<LoadedRelease> {
    const request = ++this.requestCount;
    const { project, task, product: productId, release } = this.ids;
    // The requests load the page with the change key first. Other values therefore never go stale relative to the key. Changes between the two requests cause a rejected publish request, not a missed change.
    return new Observable((subscriber) => {
      this.runningRequests++;
      const requests = this.api.getReleaseSbom(release).pipe(switchMap((page) =>
        forkJoin({
          products: this.api.getTaskProducts(project, task),
          release: this.api.getRelease(release),
          settings: this.canEdit() ? this.fetchSettings(project) : of(null),
        }).pipe(map(({ products, ...values }) => {
          const product = products.products.find(({ id }) => id === productId);
          if (!product) throw new ApiError('This product does not exist.', 404);
          return { request, page, product, ...values };
        })))).subscribe(subscriber);
      return () => {
        this.runningRequests--;
        requests.unsubscribe();
      };
    });
  }

  private fetchSettings(project: string): Observable<ProjectSettings> {
    return forkJoin({
      manufacturer: this.api.getManufacturer(project),
      licenses: loadListOrKeepLoaded(this.api.getCustomLicenses(project), () => this.settings()?.licenses),
      readers: loadListOrKeepLoaded(this.api.getLockFileParsers(project).pipe(map((readers) => readers.filter(isProjectLockFileParser))), () => this.settings()?.readers),
    });
  }

  private showReloaded(loaded: LoadedRelease): void {
    const order = [...this.orderedQuestions().keys()];
    const readAgainKeys = this.readAgainKeys();
    if (!this.applyLoaded(loaded)) return;
    const opened = this.opened();
    const key = this.draftKey();
    if (!opened) return this.showNext(order, [], false);
    if (this.saving() || this.drafts().has(key)) return;
    if (this.shownKeys().some((shown) => this.orderedQuestions().has(shown))) {
      if (!readAgainKeys.has(key) && [...this.orderedQuestions().keys()].every((open) => this.readAgainKeys().has(open))) this.showNext(order, [], false);
      return;
    }
    if (readAgainKeys.has(key)) return this.showNext(order, [key], false);
    this.nameAnswerOfAnotherPerson(opened.question, order, !!document.activeElement?.closest('app-package-question-step'));
  }

  private applyLoaded(loaded: LoadedRelease): boolean {
    if (loaded.request < this.shownRequest) return false;
    this.shownRequest = loaded.request;
    this.loadError.set(null);
    this.changeSender.storeLoadedPage(loaded.page, loaded.settings && {
      productName: loaded.product.name,
      releaseVersion: loaded.release.version ?? null,
      publishedVersion: loaded.release.published?.document_version ?? null,
      manufacturer: loaded.settings.manufacturer,
    });
    this.loaded.set(loaded);
    if (!this.packageLicenseAndCreatorById().size) this.loadReleaseLookupResults();
    if (loaded.page.state.type === 'ready') this.selectedTab.update((tab) => tab ?? (loaded.page.questions.length ? 'to-fix' : 'all-packages'));
    if (loaded.settings) this.settings.set(loaded.settings);
    this.moveDraftsToNewBuild();
    return true;
  }

  private moveDraftsToNewBuild(): void {
    const older = this.lastLoadedBuildOpenQuestions;
    const newer = this.currentOpenQuestions();
    if (!newer.allPackagesRead || this.destroyRef.destroyed) return;
    this.lastLoadedBuildOpenQuestions = newer;
    const isSameBuild = older?.evaluation === newer.evaluation;
    this.removedAnsweredQuestionKeys.update((removed) => new Set([...removed, ...(isSameBuild ? older.questions.keys() : [])].filter((key) => !newer.questions.has(key))));
    if (!older || isSameBuild) return;
    const newerKeyOf = createQuestionKeyMapper(older, newer);
    const shownKey = this.draftKey();
    const movedAnswerKeys = this.assignNextBuildQuestionKeys(newerKeyOf);
    const unmatched = [...this.drafts()].filter(([, { keys }]) => keys.some((key) => older.questions.has(key) && !newerKeyOf(key)));
    this.drafts.update((drafts) => new Map([...drafts].map(([key, stored]) => {
      const keys = movedAnswerKeys.get(key);
      if (!keys) return [key, stored];
      const question = older.questions.get(stored.keys[0]);
      const unchecked = packagesNotTickedInOlderBuild(older, newer, stored.keys[0], keys[0], question ? uncheckedPackageIds(question, stored.draft) : []);
      const manualPackageTicks = { ...stored.draft.manualPackageTicks, ...Object.fromEntries(unchecked.map((id) => [id, false])) };
      return [buildAnswerStorageKey(keys, key.startsWith(severalQuestionsPrefix)), { ...stored, keys, draft: { ...stored.draft, manualPackageTicks } }];
    })));
    this.opened.update((opened) => {
      const questions = (movedAnswerKeys.get(shownKey) ?? []).flatMap((key) => newer.questions.get(key) ?? []);
      return opened && questions.length ? { question: questions[0], several: opened.several && { ...opened.several, questions } } : opened;
    });
    for (const [key, { keys }] of unmatched) {
      const newerKey = buildAnswerStorageKey(movedAnswerKeys.get(key) ?? keys, key.startsWith(severalQuestionsPrefix));
      this.showDraftQuestionMissingMessage(older, keys, newerKey === this.draftKey());
    }
  }

  private assignNextBuildQuestionKeys(newerKeyOf: (key: string) => string | null): Map<string, string[]> {
    const drafts = this.drafts();
    const keysWithAnswer = new Set(drafts.keys());
    const movedAnswerKeys = new Map<string, string[]>();
    for (const [key, keys] of [[this.draftKey(), this.shownKeys()] as const, ...[...drafts].map(([key, stored]) => [key, stored.keys] as const)]) {
      const newerKeys = keys.flatMap((other) => newerKeyOf(other) ?? []);
      const newerKey = buildAnswerStorageKey(newerKeys, key.startsWith(severalQuestionsPrefix));
      const hasTypedAnswer = drafts.has(key);
      if (!newerKeys.length || (hasTypedAnswer && newerKey !== key && keysWithAnswer.has(newerKey))) continue;
      if (hasTypedAnswer) keysWithAnswer.add(newerKey);
      movedAnswerKeys.set(key, newerKeys);
    }
    return movedAnswerKeys;
  }

  private changedAnswerMessage(keys: readonly string[]): string {
    const { allPackagesRead, packageIds, questions } = this.currentOpenQuestions();
    const isGone = (key: string) => {
      const id = readPackageIdFromQuestionKey(key);
      return id !== productPackageId && !packageIds.has(id) && !questions.has(key);
    };
    if (!allPackagesRead || !keys.every(isGone)) return conflictText;
    return `${keys.length > 1 ? 'These packages are' : 'This package is'} not in the newest build. Copy your answer to another question.`;
  }

  private showDraftQuestionMissingMessage({ nameOf, versionOf }: BuildQuestions, keys: readonly string[], isShown: boolean): void {
    if (isShown) {
      const areAllMissingPackagesOpenAgain = () => keys.every((key) => this.shownKeys().includes(key) && this.orderedQuestions().has(key));
      return this.saveError.set({ key: this.draftKey(), text: () => (areAllMissingPackagesOpenAgain() ? null : this.changedAnswerMessage(keys)) });
    }
    const id = readPackageIdFromQuestionKey(keys[0]);
    const name = keys.length > 1 ? plural(keys.length, 'package') : `${nameOf(id)} ${versionOf(id)}`.trim();
    this.notify.notice(`${name}: ${this.changedAnswerMessage(keys)}`);
  }

  private expectsOwnAnswerEvent(): boolean {
    return !this.loaded()?.page.packages_being_read && (this.saving() || Date.now() < this.ownAnswerEventUntil);
  }

  private reloadIfSummaryChanged(release: ReleaseSummary | null): void {
    const loaded = this.loaded();
    if (!loaded) return;
    const { state } = loaded.page;
    if (release?.evaluation !== loaded.release.evaluation || release?.state.type !== 'ready' || state.type !== 'ready') return this.reload.next();
    if (state.open_questions_can_change && !release.state.open_questions_can_change) return this.reload.next();
    if (release.state.open_questions === state.open_questions && release.state.all_packages_known === state.all_packages_known) {
      this.ownAnswerEventUntil = 0;
      this.loaded.set({ ...loaded, release });
      return;
    }
    (this.expectsOwnAnswerEvent() ? this.checkSummary : this.reload).next();
  }

  private applyResult(reply: SaveAnswersResponse | null, answered: readonly OpenQuestionId[]): void {
    const keys = answered.map(getQuestionKey);
    this.selected.update((selected) => new Set([...selected].filter((key) => !keys.includes(key))));
    this.ownAnswerEventUntil = Date.now() + savedAnswerRecountDelayInMilliseconds;
    if (!reply) {
      if (this.shownRequest <= this.lastNoPageRequestNumber) this.reload.next();
      return;
    }
    const needsReload = this.runningRequests || this.changeSender.pageReloadedWhileChangePending || reply.sbom.state.type !== 'ready';
    this.shownRequest = ++this.requestCount;
    const page = this.changeSender.mergeReplyIntoNewestPage(reply);
    this.loaded.update((loaded) => loaded && { ...loaded, page });
    this.moveDraftsToNewBuild();
    if (needsReload || this.changeSender.needsFullReload) this.reload.next();
  }

  private runWhileSaving<T>(request: Observable<T>): Observable<T> {
    return this.changeSender.runChangeAfterEarlierChanges(this.sendAndReloadIfRefused(request));
  }

  private sendAndReloadIfRefused<T>(request: Observable<T>): Observable<T> {
    return defer(() => {
      this.saving.set(true);
      return this.reloadIfReleaseChangedBeforeSend().pipe(
        switchMap(() => request),
        catchError((error: unknown) => {
          if (!needsReloadAfterRefusedChange(error)) return throwError(() => error);
          return this.reloadAndShow().pipe(
            catchError((reloadError: unknown) => throwError(() => (isReleaseChangedMeanwhile(error) ? reloadError : error))),
            switchMap(() => throwError(() => error)),
          );
        }),
        tap({ next: () => this.saving.set(false), error: () => this.saving.set(false) }),
      );
    });
  }

  private finishSave(result: SentAnswerResult, answered: readonly OpenQuestionId[], onUndone?: () => void): void {
    const { reply, savedText, undo } = result;
    this.clearAnsweredDrafts(answered.map(getQuestionKey));
    this.applyResult(reply, answered);
    if (undo) this.notify.successWithUndo(`Saved: ${savedText}`, () => this.undo(undo, answered, onUndone));
    else this.notify.success(`Saved: ${savedText}`);
  }

  private showAnswerSaved(result: SentAnswerResult, answered: readonly OpenQuestionId[]): void {
    const order = [...this.orderedQuestions().keys()];
    this.finishSave(result, answered);
    this.openNextQuestionIfClosed(order);
  }

  private undo(undo: NonNullable<SentAnswerResult['undo']>, answered: readonly OpenQuestionId[], onUndone?: () => void): void {
    this.undoSavedAnswersAfterSave(undo, answered).subscribe({
      next: () => {
        if (this.destroyRef.destroyed) this.notify.success('Undone');
        else onUndone?.();
      },
      error: (error: unknown) => {
        const undoCanRetry = isReleaseChangedMeanwhile(error) || (error instanceof ApiError && (error.isReplyLost || error.unreachable));
        if (undoCanRetry) this.notify.noticeWithUndo(undoErrorText(error), () => this.undo(undo, answered, onUndone));
        else this.notify.failure('Failed to undo the answer', error);
      },
    });
  }

  private undoSavedAnswersAfterSave(undo: NonNullable<SentAnswerResult['undo']>, answered: readonly OpenQuestionId[]): Observable<SaveAnswersResponse | null> {
    return this.changeSender.runChangeAfterEarlierChanges(defer(() => {
      const order = [...this.orderedQuestions().keys()];
      let undoRequestError: unknown;
      const undone = defer(undo).pipe(
        tap({ error: (error: unknown) => (undoRequestError = error) }),
        switchMap((reply) => this.loadPageAfterSettingsChange(reply, reply)),
      );
      return this.sendAndReloadIfRefused(undone).pipe(
        catchError((error: unknown) => throwError(() => undoRequestError ?? error)),
        tap({
          next: (reply) => {
            this.applyResult(reply, answered);
            this.openNextQuestionIfClosed(order);
          },
          error: () => this.openNextQuestionIfClosed(order),
        }),
      );
    }));
  }

  private showOpenQuestions(questions: readonly OpenQuestion[]): void {
    const { allPackagesRead, questions: openQuestions } = this.currentOpenQuestions();
    const firstOpen = questions.map(getQuestionKey).find((key) => openQuestions.has(key));
    const isNewestPage = allPackagesRead && this.shownRequest > this.lastNoPageRequestNumber;
    if (!firstOpen && isNewestPage) return this.notify.notice(this.closedQuestionAnswerText(questions));
    if (questions.length === 1) return this.openQuestion(questions[0]);
    this.showsQuestion.set(false);
    afterNextRender(() => this.list()?.focusRow(firstOpen ?? getQuestionKey(questions[0])), { injector: this.injector });
  }

  private openNextQuestionIfClosed(order: readonly string[]): void {
    const keys = this.shownKeys();
    if (this.drafts().has(this.draftKey()) || keys.some((key) => this.orderedQuestions().has(key))) return;
    this.showNext(order, keys, false);
  }

  private checkAfterFailure(error: unknown, older: BuildQuestions | null, questions: readonly OpenQuestion[], answeredKey: string, order: readonly string[]): void {
    const [question] = questions;
    const notifyFailure = () => {
      const name = questions.length > 1 ? plural(questions.length, 'package') : this.nameOf()(question.package);
      this.notify.failure(`Failed to save the answer for ${name}`, error);
    };
    if (this.destroyRef.destroyed) return notifyFailure();
    const newerKeyOf = createQuestionKeyMapper(older, this.currentOpenQuestions());
    const answeredKeys = questions.map(getQuestionKey);
    const newerKeys = answeredKeys.flatMap((other) => newerKeyOf(other) ?? []);
    const keys = newerKeys.length ? newerKeys : answeredKeys;
    const key = this.draftKey() === answeredKey || this.drafts().has(answeredKey) ? answeredKey : buildAnswerStorageKey(keys, answeredKey.startsWith(severalQuestionsPrefix));
    const isOpen = keys.some((other) => this.orderedQuestions().has(other));
    const isPackageGone = question.package !== productPackageId && !this.packages().has(question.package) && !this.orderedQuestions().has(getQuestionKey(question));
    const isOfOlderBuild = isPackageGone || isReleaseChangedMeanwhile(error);
    if (!isOpen && !isOfOlderBuild && needsReloadAfterRefusedChange(error)) {
      if (this.draftKey() === key) this.nameAnswerOfAnotherPerson(question, order);
      else this.notify.notice(this.anotherPersonAnswerText(question));
      return;
    }
    this.saveError.set({ key, text: () => (isOfOlderBuild ? this.changedAnswerMessage(keys) : apiErrorMessage(error, 'Failed to save the answer')) });
    if (this.draftKey() !== key) notifyFailure();
  }

  private anotherPersonAnswerText(question: OpenQuestion): string {
    return `${this.nameOf()(question.package)}: Another person answered this question.${this.answerSentence(question)}`;
  }

  private closedQuestionAnswerText(questions: readonly OpenQuestion[]): string {
    if (questions.length > 1) return `${plural(questions.length, 'package')}: These questions are no longer open.`;
    return `${this.nameOf()(questions[0].package)}: This question is no longer open.${this.answerSentence(questions[0])}`;
  }

  private answerSentence(question: OpenQuestion): string {
    const value = findSavedValueForClosedQuestion(this.loaded()!.page, question);
    return value ? ` The answer is ${value}.` : '';
  }

  private nameAnswerOfAnotherPerson(question: OpenQuestion, order: readonly string[], moveFocus = true): void {
    this.note.set(this.anotherPersonAnswerText(question));
    this.showNext(order, [getQuestionKey(question)], moveFocus);
  }

  private showNext(order: readonly string[], answered: readonly string[], moveFocus = true): void {
    const open = this.orderedQuestions();
    const after = Math.max(-1, ...answered.map((key) => order.indexOf(key)));
    const next = [...order.slice(after + 1), ...order.slice(0, after + 1), ...open.keys()].find((key) => open.has(key) && !this.readAgainKeys().has(key));
    const question = next ? open.get(next)! : null;
    this.opened.set(question && { question, several: null });
    if (moveFocus) this.focusShownPart();
  }

  private show(opened: OpenedQuestion): void {
    this.opened.set(opened);
    this.showsQuestion.set(true);
    this.focusShownPart();
  }

  private focusShownPart(): void {
    afterNextRender(() => {
      const step = this.step();
      if (step) step.focusHeading();
      else this.doneMessage()?.nativeElement.focus();
    }, { injector: this.injector });
  }

  private draftOf(question: OpenQuestion, key: string): QuestionDraft {
    const stored = this.drafts().get(key);
    const several = this.several()?.questions;
    const choices = several ? sharedOpenQuestionChoices(several) : getOpenQuestionChoices(question);
    if (!stored) return { ...createInitialValuesFromFirstSuggestion(question, choices), checkedLibraryNames: getInitialCheckedLibraries(several ?? [question]) };
    const { draft, suggestion } = stored;
    const isOffered = choices.some(({ choice }) => choice === draft.choice);
    return isOffered && suggestionOf(question, draft) === suggestion ? draft : { ...draft, choice: '' };
  }

  private listUnsavedDrafts(): QuestionDraft[] {
    return [...this.drafts()].flatMap(([key, { keys, draft }]) => {
      if (key !== this.draftKey() && keys.every((other) => this.removedAnsweredQuestionKeys().has(other))) return [];
      const question = this.orderedQuestions().get(key);
      const isChanged = !question || JSON.stringify(draft) !== JSON.stringify(createInitialValuesFromFirstSuggestion(question));
      return isChanged ? [draft] : [];
    });
  }

  private listUnsavedValueDrafts(): QuestionDraft[] {
    const isInRelease = (id: string) => id === productPackageId || this.packages().has(id);
    return [...this.unsavedValueDrafts()].flatMap(([key, { draft }]) => (isInRelease(readPackageIdFromQuestionKey(key)) ? [draft] : []));
  }

  private clearAnsweredDrafts(answered: readonly string[]): void {
    const openQuestions = this.orderedQuestions();
    const isAnswered = (key: string) => answered.includes(key);
    const listOpen = (keys: readonly string[]) => keys.filter((key) => openQuestions.has(key) && !isAnswered(key));
    const shownKey = this.draftKey();
    this.drafts.update((drafts) => {
      const kept = new Map([...drafts].filter(([, { keys }]) => !keys.some(isAnswered)));
      for (const [key, stored] of drafts) {
        const keys = listOpen(stored.keys);
        const storageKey = buildAnswerStorageKey(keys, keys.length > 1);
        if (stored.keys.some(isAnswered) && keys.length && (key === shownKey || !kept.has(storageKey))) kept.set(storageKey, { ...stored, keys });
      }
      return kept;
    });
    this.unsavedValueDrafts.update((drafts) => new Map([...drafts].filter(([key]) => !isAnswered(key))));
    this.opened.update((opened) => {
      const keys = opened?.several?.questions.map(getQuestionKey) ?? [];
      const questions = listOpen(keys).map((key) => openQuestions.get(key)!);
      if (!opened?.several || !questions.length || !keys.some(isAnswered)) return opened;
      return { question: questions[0], several: questions.length > 1 ? { ...opened.several, questions } : null };
    });
  }

  private restoreDraftsAfterUndo(typed: readonly (readonly [string, StoredDraft])[]): void {
    const openAgain = typed.filter(([, { keys }]) => keys.every((key) => this.orderedQuestions().has(key)));
    this.drafts.update((drafts) => new Map([...openAgain, ...drafts]));
  }

  private useCreatedLicense(license: ProjectLicense, key: string, keys: readonly string[], draft: QuestionDraft): void {
    this.settings.update((known) => known && { ...known, licenses: [...known.licenses, license] });
    this.drafts.update((drafts) => new Map(drafts).set(key, { keys, draft: { ...draft, choice: 'license', license: license.license_ref }, suggestion: null }));
  }

  private countPackagesMatchingFilter(filter: PackageUnknownOrMissingFilter): number {
    return this.loaded()?.page.packages.filter(packageRowMatchCheckByFilter[filter]).length ?? 0;
  }

  private needsPublicPackageLookup(question: OpenQuestion): boolean {
    const { package: id } = question;
    return !!getPublicPackageField(question) && !!this.packages().get(id)?.license_lookup_available && !this.packageLicenseAndCreatorById().has(id);
  }

  private loadReleaseLookupResults(): void {
    const key = this.releaseStateKey();
    const evaluation = this.loaded()?.page.evaluation;
    const results = key ? readReleaseLookupResults(this.ids.release, key) : new Map<string, PublicPackageValues>();
    if (results.size) this.packageLicenseAndCreatorById.set(new Map([...results].map(([id, values]) => [id, { ...values, evaluation }])));
  }

  private saveOpenQuestionLookupResults(): void {
    const key = this.releaseStateKey();
    if (!key) return;
    const evaluation = this.loaded()?.page.evaluation;
    const openIds = new Set(this.serverQuestions().filter(getPublicPackageField).map(({ package: id }) => id));
    const results = [...this.packageLicenseAndCreatorById()].filter(([id, found]) => found.evaluation === evaluation && openIds.has(id));
    saveReleaseLookupResults(this.ids.release, key, new Map(results));
  }

  private openQuestionNames(field: PublicPackageField): string {
    const found = this.packageLicenseAndCreatorById();
    const questions = this.questions().filter((question) => getPublicPackageField(question) === field && found.has(question.package));
    return joinNamesWithMoreCount(questions.map(({ package: id }) => this.nameOf()(id)));
  }

  private followLiveUpdates(): void {
    const { project, task, release } = this.ids;
    this.liveSubscription.unsubscribe();
    this.liveUpdatesEnded.set(false);
    this.liveSubscription = this.live
      .connect<LiveEvent>(apiPath`tasks/${project}/${task}/live`, createResyncOnLiveSocketReconnectCallback(() => this.reload.next()))
      .pipe(filter(({ event, content }) => event === 'release.state_changed' && content.release === release), takeUntilDestroyed(this.destroyRef))
      .subscribe({
        next: () => {
          this.unreadLockFileReloadStartCount.update((count) => count + 1);
          (this.expectsOwnAnswerEvent() ? this.checkSummary : this.reload).next();
        },
        complete: () => this.liveUpdatesEnded.set(true),
      });
  }
}

function readReleaseIds(params: ParamMap): { project: string; task: string; product: string; release: string } {
  const read = (name: string) => params.get(name) ?? '';
  return { project: read('project'), task: read('task'), product: read('product'), release: read('release') };
}

function buildAnswerStorageKey(keys: readonly string[], isSeveral: boolean): string {
  return isSeveral ? `${severalQuestionsPrefix}${JSON.stringify(keys)}` : (keys[0] ?? '');
}

function suggestionOf(question: OpenQuestion, { choice }: QuestionDraft): string | null {
  return choice.startsWith('suggestion:') ? (question.suggestions[Number(choice.slice('suggestion:'.length))]?.value ?? '') : null;
}

function loadListOrKeepLoaded<T>(request: Observable<T[]>, loadedList: () => T[] | undefined): Observable<T[]> {
  return request.pipe(catchError((error: unknown) => {
    const list = loadedList();
    return list ? of(list) : throwError(() => error);
  }));
}
