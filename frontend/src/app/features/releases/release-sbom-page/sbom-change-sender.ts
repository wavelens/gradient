/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { AsyncSubject, Observable, catchError, defer, finalize, map, of, switchMap, take, tap, throwError } from 'rxjs';
import type { AnswersRequest, ManufacturerResponse, PublishSbomRequest, PublishedSbom, ReleaseSbomResponse, SaveAnswersResponse, SupplierSbomUploadForm, UndoAnswersRequest } from '@core/models';
import { ApiError } from '@core/services/api.service';
import type { SbomApiService } from '@core/services/sbom-api.service';
import { applySbomSaveReply } from './merge-save-reply';

type SeenSbomVersion = UndoAnswersRequest;

export interface AdditionalChangeKeyValues {
  productName: string;
  releaseVersion: string | null;
  publishedVersion: number | null;
  manufacturer: ManufacturerResponse;
}

interface PublishableReleaseState extends AdditionalChangeKeyValues {
  page: ReleaseSbomResponse;
}

/** Publish requests send the change key of the last release state that was fully loaded and shown in the publish dialog. The server can't accept the request if something changed since then. */
export class SbomChangeSender {
  private latestPage: ReleaseSbomResponse | null = null;
  private latestPageAtSend: ReleaseSbomResponse | null = null;
  private latestReleaseState: PublishableReleaseState | null = null;
  private publishDialogState: PublishableReleaseState | null = null;
  private lastChangeFinished: Observable<unknown> = of(null);
  private readonly answerGroupsWithLostUndoReply = new Set<string>();

  constructor(
    private readonly api: Pick<SbomApiService, 'saveAnswers' | 'undoAnswers' | 'uploadContents' | 'publishReleaseSbom'>,
    private readonly release: string,
  ) {}

  runChangeAfterEarlierChanges<T>(change: Observable<T>): Observable<T> {
    return defer(() => {
      const earlierFinished = this.lastChangeFinished;
      const finished = new AsyncSubject<unknown>();
      this.lastChangeFinished = finished;
      return earlierFinished.pipe(
        switchMap(() => change),
        take(1),
        finalize(() => earlierFinished.subscribe(finished)),
      );
    });
  }

  get pageReloadedWhileChangePending(): boolean {
    return this.latestPageAtSend !== this.latestPage;
  }

  get needsFullReload(): boolean {
    return this.latestReleaseState?.page !== this.latestPage;
  }

  storeLoadedPage(page: ReleaseSbomResponse, values?: AdditionalChangeKeyValues | null): void {
    this.latestPage = page;
    if (values) this.latestReleaseState = { ...values, page };
  }

  mergeReplyIntoNewestPage({ sbom }: SaveAnswersResponse): ReleaseSbomResponse {
    const page = applySbomSaveReply(this.latestPage!, sbom);
    if (!sbom.all_packages_returned && !this.needsFullReload) {
      const isShown = this.publishDialogShowsNewestState();
      this.latestReleaseState = { ...this.latestReleaseState!, page };
      if (isShown) this.publishDialogState = this.latestReleaseState;
    }
    this.latestPage = page;
    return page;
  }

  markNewestPublishableStateAsShown(): void {
    this.publishDialogState = this.latestReleaseState;
  }

  saveAnswers(answers: Omit<AnswersRequest, keyof SeenSbomVersion>): Observable<SaveAnswersResponse> {
    return this.send((seen) => this.api.saveAnswers(this.release, { ...answers, ...seen }));
  }

  undoAnswers(answerGroup: string): Observable<SaveAnswersResponse | null> {
    return this.send((seen) => this.api.undoAnswers(this.release, answerGroup, seen)).pipe(
      catchError((error: unknown) => {
        const isUndone = error instanceof ApiError && error.code === 'answers_already_undone';
        if (isUndone && this.answerGroupsWithLostUndoReply.has(answerGroup)) return of(null);
        if (error instanceof ApiError && error.isReplyLost) this.answerGroupsWithLostUndoReply.add(answerGroup);
        return throwError(() => error);
      }),
    );
  }

  uploadContents(upload: Omit<SupplierSbomUploadForm, keyof SeenSbomVersion>): Observable<SaveAnswersResponse> {
    return this.send((seen) => this.api.uploadContents(this.release, { ...upload, ...seen }));
  }

  saveManufacturerIfReleaseUnchanged(save: () => Observable<ManufacturerResponse>, reloadPage: Observable<unknown>): Observable<void> {
    return reloadPage.pipe(
      tap(() => requireReleaseUnchanged(this.publishDialogShowsNewestState())),
      switchMap(save),
      switchMap((saved) => reloadPage.pipe(tap(() => requireReleaseUnchanged(onlyManufacturerNameAndContactDiffer(this.publishDialogState!, this.latestReleaseState!, saved))))),
      map(() => this.markNewestPublishableStateAsShown()),
    );
  }

  publish(request: Omit<PublishSbomRequest, keyof SeenSbomVersion>): Observable<PublishedSbom> {
    return defer(() => {
      const page = this.publishDialogState?.page;
      requireReleaseUnchanged(!!page?.change_key);
      return this.api.publishReleaseSbom(this.release, { ...request, ...readPageChangeIds(page!) });
    });
  }

  private publishDialogShowsNewestState(): boolean {
    const shown = this.publishDialogState;
    return !!shown && !this.needsFullReload && shown.page.change_key === this.latestReleaseState?.page.change_key;
  }

  private send<T>(request: (seen: SeenSbomVersion) => Observable<T>): Observable<T> {
    return defer(() => {
      this.latestPageAtSend = this.latestPage;
      return request(readPageChangeIds(this.latestPage));
    });
  }
}

function readPageChangeIds(page: ReleaseSbomResponse | null): SeenSbomVersion {
  return { evaluation: page?.evaluation ?? null, change_key: page?.change_key };
}

function requireReleaseUnchanged(isUnchanged: boolean): void {
  if (!isUnchanged) throw new ApiError('The release changed.', 409, 'release_changed_meanwhile');
}

function onlyManufacturerNameAndContactDiffer(before: PublishableReleaseState, after: PublishableReleaseState, { name, contact }: ManufacturerResponse): boolean {
  const serializeOtherValues = ({ page, productName, releaseVersion, publishedVersion, manufacturer }: PublishableReleaseState) =>
    JSON.stringify([
      page.evaluation, page.state.type, page.packages_being_read, page.product_license, page.roots, page.state.type === 'ready' && page.state.all_packages_known,
      page.questions
        .filter(({ kind }) => kind.type !== 'manufacturer')
        .map((question) => ({ ...question, suggestions: question.suggestions.filter(({ found_in }) => found_in !== 'manufacturer'), suggestions_differ: false })),
      page.packages.map(({ from_product_settings, creator, ...row }) => ({ ...row, creator: from_product_settings && creator === name ? null : creator })),
      productName, releaseVersion, publishedVersion, manufacturer.security_contact ?? null, manufacturer.signing_cache ?? null,
    ]);
  return after.manufacturer.name === name && after.manufacturer.contact === contact && serializeOtherValues(before) === serializeOtherValues(after);
}
