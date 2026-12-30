/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, ElementRef, Injector, OnInit, afterNextRender, computed, inject, input, model, output, signal, viewChild } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Observable, catchError, concat, concatMap, forkJoin, from, map, of, switchMap, throwError } from 'rxjs';
import type { ProductResponse, PublishedSbom, ReleaseSbomResult, ReleaseSummary } from '@core/models';
import { ApiError, apiErrorMessage } from '@core/services/api.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import {
  ButtonComponent,
  CheckboxComponent,
  DialogComponent,
  FormFieldComponent,
  IconComponent,
  InputDirective,
  LoadStateComponent,
  SubmitDirective,
} from '@gradient/ui/ui';
import { unsavedChanges } from '@shared/forms';
import { getReleaseHeading, getReleaseStateDisplay, isReadyReleaseWithUnknownPackage, storePathWithoutPackageText } from '@shared/releases';
import { plural } from '@shared/text';
import { StatusBadgeComponent } from '@shared/ui';
import { entryCountBeforeShowAll } from '../searchable-package-checklist.component';

const maxReleasesPerPublishRequest = 20;
type PublishResult = Omit<ReleaseSbomResult, 'published'> & { published?: Pick<PublishedSbom, 'document_version'> | null };

const changedMeanwhileText = 'Another person or a newer build changed the release.';

@Component({
  selector: 'app-changed-sbom-releases-dialog',
  standalone: true,
  imports: [
    FormsModule,
    ButtonComponent,
    CheckboxComponent,
    DialogComponent,
    FormFieldComponent,
    IconComponent,
    InputDirective,
    LoadStateComponent,
    StatusBadgeComponent,
    SubmitDirective,
  ],
  templateUrl: './changed-sbom-releases-dialog.component.html',
  styleUrl: './changed-sbom-releases-dialog.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ChangedSbomReleasesDialogComponent implements OnInit {
  private sbom = inject(SbomApiService);
  private injector = inject(Injector);
  private releaseList = viewChild<ElementRef<HTMLElement>>('releaseList');

  product = input.required<ProductResponse>();
  visible = model(true);
  hide = output<void>();
  published = output<void>();

  protected releases = signal<ReleaseSummary[] | null>(null);
  protected loadError = signal<unknown>(null);
  protected unticked = signal<readonly string[]>([]);
  protected reason = signal('');
  protected publishing = signal(false);
  protected error = signal<string | null>(null);
  protected results = signal<PublishResult[]>([]);
  protected finishedReleaseCount = signal<number | null>(null);
  private reasonRequiredReleaseIds = signal<readonly string[]>([]);
  private publishedVersionBeforeLostReply = new Map<string, number>();

  private openReleases = computed(() => {
    const finished = new Set(this.results().map(({ release }) => release));
    return (this.releases() ?? []).filter(({ id }) => !finished.has(id));
  });
  protected rows = computed(() => this.openReleases().map((release) => {
    const { state } = release;
    const incomplete = state.type === 'ready' && (state.open_questions > 0 || !state.all_packages_known || this.reasonRequiredReleaseIds().includes(release.id));
    const cannotPublishReason = state.type !== 'ready' ? 'Not read yet'
      : state.has_unread_lock_files ? 'Lock files not read yet'
      : !incomplete || !this.product().publish_only_when_complete ? null
      : isReadyReleaseWithUnknownPackage(state) ? storePathWithoutPackageText : 'Answer its open questions first';
    return {
      id: release.id,
      evaluation: release.evaluation,
      version: getReleaseHeading(release),
      status: getReleaseStateDisplay(release, this.product()),
      incomplete,
      cannotPublishReason,
      ticked: !cannotPublishReason && !this.unticked().includes(release.id),
    };
  }));
  private allReleasesVisible = signal(false);
  protected shownReleases = computed(() => (this.allReleasesVisible() ? this.rows() : this.rows().slice(0, entryCountBeforeShowAll)));
  protected ticked = computed(() => this.rows().filter((row) => row.ticked));
  protected needsReason = computed(() => this.ticked().some((row) => row.incomplete));
  protected blockedReason = computed(() => {
    if (!this.ticked().length) return 'Select at least one release';
    return this.needsReason() && !this.reason().trim() ? 'Enter a reason' : null;
  });
  protected publishLabel = computed(() => `Publish ${plural(this.ticked().length, 'update')}`);
  protected isFinished = signal(false);
  protected hasFailedRelease = computed(() => this.results().some(({ failure }) => failure));
  protected progress = computed(() => {
    const finished = this.finishedReleaseCount();
    return finished === null ? '' : `${finished} of ${finished + this.ticked().length}`;
  });
  protected resultRows = computed(() => this.results().map(({ release, published, failure }) => ({
    id: release,
    version: this.versionOf(release),
    failed: !!failure,
    text: failure?.code === 'release_changed_meanwhile' ? changedMeanwhileText : (failure?.message ?? `SBOM ${published?.document_version} published`),
  })));

  constructor() {
    unsavedChanges(() => null, 'SBOM updates', () => this.publishing());
  }

  ngOnInit(): void {
    this.load();
  }

  protected load(): void {
    this.loadError.set(null);
    this.sbom.getChangedReleases(this.product().id).subscribe({
      next: (releases) => this.releases.set(releases),
      error: (error: unknown) => this.loadError.set(error),
    });
  }

  protected showAllReleases(): void {
    this.allReleasesVisible.set(true);
    const usable = this.publishing() ? [] : this.rows().flatMap(({ cannotPublishReason }, index) => (cannotPublishReason ? [] : [index]));
    const next = usable.find((index) => index >= entryCountBeforeShowAll) ?? usable[0];
    afterNextRender(() => {
      const list = this.releaseList()!.nativeElement;
      (list.querySelectorAll('input')[next] ?? list).focus();
    }, { injector: this.injector });
  }

  protected tick(release: string, ticked: boolean): void {
    this.unticked.update((ids) => (ticked ? ids.filter((id) => id !== release) : [...ids, release]));
  }

  protected publish(): void {
    if (this.publishing() || this.blockedReason()) return;
    this.publishing.set(true);
    this.error.set(null);
    const reason = this.needsReason() ? this.reason().trim() : null;
    const seenReleases = this.ticked().map(({ id: release, evaluation }) => ({ release, evaluation }));
    const groups = Array.from({ length: Math.ceil(seenReleases.length / maxReleasesPerPublishRequest) }, (_, index) =>
      seenReleases.slice(index * maxReleasesPerPublishRequest, (index + 1) * maxReleasesPerPublishRequest),
    );

    if (groups.length > 1) this.finishedReleaseCount.set(0);
    from(groups).pipe(
      concatMap((group) => {
        const releases = group.map(({ release }) => release);
        return this.sbom.publishUpdates(this.product().id, { releases, seen_releases: group, reason }).pipe(
          switchMap((results) => this.replaceNothingChangedAfterLostReply(results)),
          catchError((error: unknown) => this.findPublishedAfterLostReply(releases, error)),
        );
      }),
    ).subscribe({
      next: (results) => {
        this.results.update((earlier) => [...earlier, ...results]);
        this.finishedReleaseCount.update((count) => (count === null ? null : count + results.length));
      },
      error: (error: unknown) => this.restoreRefusedReleases(apiErrorMessage(error, 'Failed to publish the updates.')),
      complete: () => this.restoreRefusedReleases(null),
    });
  }

  protected tryFailedReleasesAgain(): void {
    this.publishing.set(true);
    this.reloadReleases(this.results().filter(({ failure }) => failure).map(({ release }) => release), () => {
      this.isFinished.set(false);
      this.publishing.set(false);
    });
  }

  private findPublishedAfterLostReply(releases: string[], error: unknown): Observable<PublishResult[]> {
    if (!(error instanceof ApiError && error.isReplyLost)) return throwError(() => error);
    for (const { id, published } of this.releases()!) {
      if (releases.includes(id) && !this.publishedVersionBeforeLostReply.has(id)) this.publishedVersionBeforeLostReply.set(id, published?.document_version ?? 0);
    }
    return this.loadPublishedSinceLostReply(releases).pipe(
      switchMap((published) => (published.length === releases.length ? of(published) : concat(of(published), throwError(() => error)))),
    );
  }

  private replaceNothingChangedAfterLostReply(results: PublishResult[]): Observable<PublishResult[]> {
    const unchanged = results.filter(({ failure }) => failure?.code === 'nothing_changed').map(({ release }) => release);
    return this.loadPublishedSinceLostReply(unchanged).pipe(
      map((published) => results.map((result) => published.find(({ release }) => release === result.release) ?? result)),
    );
  }

  private loadPublishedSinceLostReply(releases: readonly string[]): Observable<PublishResult[]> {
    const lost = releases.filter((release) => this.publishedVersionBeforeLostReply.has(release));
    if (!lost.length) return of([]);
    return forkJoin(lost.map((release) => this.sbom.getRelease(release).pipe(catchError(() => of(null))))).pipe(
      map((newest) => newest.flatMap((release): PublishResult[] =>
        (release?.published && release.published.document_version > this.publishedVersionBeforeLostReply.get(release.id)!
          ? [{ release: release.id, published: release.published, failure: null }] : []))),
    );
  }

  private stopPublishing(error: string | null): void {
    this.publishing.set(false);
    this.isFinished.set(!error && this.results().length > 0);
    this.finishedReleaseCount.set(null);
    this.error.set(error);
    if (this.results().length) this.published.emit();
  }

  private restoreRefusedReleases(failure: string | null): void {
    const refusedWith = (code: string) => this.results().filter(({ failure }) => failure?.code === code).map(({ release }) => release);
    const changed = refusedWith('release_changed_meanwhile');
    const withoutReason = refusedWith('publish_reason_required');
    const refused = [...changed, ...withoutReason];
    if (!refused.length) {
      this.stopPublishing(failure);
      return;
    }
    const versions = new Map(refused.map((release) => [release, this.versionOf(release)]));
    this.reloadReleases(refused, () => {
      const refusedReleasesSentence = (releases: string[], text: string) => {
        const unpublished = releases.filter((id) => !this.results().some(({ release }) => release === id));
        return unpublished.length ? [`${unpublished.map((release) => versions.get(release)).join(', ')}: ${text}`] : [];
      };
      this.reasonRequiredReleaseIds.set(withoutReason);
      this.stopPublishing([
        ...(failure ? [failure] : []),
        ...refusedReleasesSentence(changed, `${changedMeanwhileText} Publish again to use the newest state.`),
        ...refusedReleasesSentence(withoutReason, 'An incomplete SBOM needs a reason. Enter a reason and publish again.'),
      ].join(' ') || null);
    });
  }

  private reloadReleases(refused: readonly string[], onLoaded: () => void): void {
    const kept = this.results().filter(({ release }) => !refused.includes(release));
    this.sbom.getChangedReleases(this.product().id).pipe(
      catchError(() => of(this.releases()!)),
      switchMap((newest) => {
        const missing = this.releases()!.filter(({ id }) => !kept.some(({ release }) => release === id) && !newest.some((release) => release.id === id));
        return this.loadPublishedSinceLostReply(missing.map(({ id }) => id)).pipe(map((published) => ({ newest, published })));
      }),
    ).subscribe(({ newest, published }) => {
      const results = [...kept, ...published];
      const isFinished = ({ id }: ReleaseSummary) => results.some(({ release }) => release === id);
      this.releases.update((earlier) => [...earlier!.filter(isFinished), ...newest.filter((release) => !isFinished(release))]);
      this.results.set(results);
      onLoaded();
    });
  }

  private versionOf(release: string): string {
    return getReleaseHeading(this.releases()!.find(({ id }) => id === release)!);
  }
}
