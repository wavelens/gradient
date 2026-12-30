/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, type Signal, type WritableSignal, computed, effect, inject, input, signal, untracked } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { type Observable, Subject, catchError, map, of, switchMap } from 'rxjs';
import type { ProductResponse, PublishedSbom, PublishedSbomVersion, ReleaseSummary } from '@core/models';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { ButtonComponent, CopyFieldComponent, EmptyStateComponent, LoadStateComponent } from '@gradient/ui/ui';
import { ConfirmService } from '@shared/confirm';
import { ServerTimestampToLocalDateTimePipe, plural } from '@shared/text';
import { StatusBadgeComponent } from '@shared/ui';
import { createDownloadReleaseSbom, sbomFileFormats } from '../create-download-release-sbom';
import type { ReleaseAnswerContext } from '../release-answer-context';
import { getAttachmentStatusTextAndLink } from './attachment-status';
import { PublishedVersionComparison } from './published-version-comparison.component';

interface PublishedVersionList<T> {
  list: WritableSignal<T[] | null>;
  loadError: Signal<unknown>;
  load: () => void;
}

function loadPublishedVersionList<T>(key: () => string, request: () => Observable<T[]>, canStillChange: (list: T[]) => boolean = () => false): PublishedVersionList<T> {
  const list = signal<T[] | null>(null);
  const loadError = signal<unknown>(null);
  const requests = new Subject<void>();
  let requestedKey: string | null = null;
  requests.pipe(
    switchMap(() => request().pipe(
      map((loaded) => ({ loaded, error: null as unknown })),
      catchError((error: unknown) => of({ loaded: null, error })),
    )),
    takeUntilDestroyed(),
  ).subscribe(({ loaded, error }) => {
    loadError.set(error);
    if (loaded) list.set(loaded);
    else requestedKey = null;
  });
  const load = () => untracked(() => {
    requestedKey = key();
    requests.next();
  });
  effect(() => {
    if (key() !== requestedKey || canStillChange(untracked(list) ?? [])) load();
  });
  return { list, loadError: loadError.asReadonly(), load };
}

@Component({
  selector: 'app-published-versions',
  imports: [ButtonComponent, CopyFieldComponent, EmptyStateComponent, LoadStateComponent, PublishedVersionComparison, ServerTimestampToLocalDateTimePipe, StatusBadgeComponent],
  templateUrl: './published-versions.component.html',
  styleUrl: './published-versions.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class PublishedVersionsComponent {
  private readonly api = inject(SbomApiService);
  private readonly confirm = inject(ConfirmService);
  private readonly notify = inject(NotifyService);
  private readonly destroyRef = inject(DestroyRef);
  protected readonly download = createDownloadReleaseSbom();
  protected readonly formats = sbomFileFormats;

  readonly context = input.required<ReleaseAnswerContext>();
  readonly product = input.required<ProductResponse>();
  readonly release = input.required<ReleaseSummary>();
  readonly gitHostName = input.required<string>();

  protected readonly attaching = signal<number | null>(null);
  protected readonly opened = signal<number | null>(null);
  private readonly releaseVersionList = loadPublishedVersionList<PublishedSbom>(
    () => JSON.stringify([this.release().id, this.release().published?.document_version]),
    () => this.api.listPublishedSbomVersions(this.release().id),
    ([latest]) => !!latest?.attachment_status && latest.attachment_status !== 'Attached',
  );
  private readonly productVersionList = loadPublishedVersionList<PublishedSbomVersion>(
    () => {
      const otherReleases = this.product().releases.filter(({ id }) => id !== this.release().id);
      return JSON.stringify([this.product().id, ...[this.release(), ...otherReleases].filter(({ published }) => published).map(({ id, published }) => [id, published!.document_version])]);
    },
    () => this.api.listProductPublishedSboms(this.product().id),
  );
  protected readonly versions = this.releaseVersionList.list;
  protected readonly loadError = this.releaseVersionList.loadError;
  protected readonly load = this.releaseVersionList.load;
  protected readonly productVersions = computed(() => this.productVersionList.list() ?? []);
  protected readonly productSbomsLoadError = computed(() => (this.productVersionList.list() ? null : this.productVersionList.loadError()));
  protected readonly reloadPublishedSboms = this.productVersionList.load;

  protected readonly plural = plural;
  protected readonly rows = computed(() => (this.versions() ?? []).map((version, index) => {
    const attachment = getAttachmentStatusTextAndLink(version, this.release(), this.product(), this.gitHostName());
    return {
      version,
      badge: version.open_questions ? plural(version.open_questions, 'open question') : version.complete ? 'Complete' : 'Incomplete',
      attachment,
      canTryAgain: !!attachment?.canTryAgain && index === 0 && this.context().canEdit,
    };
  }));

  protected toggle(documentVersion: number, isOpen: boolean): void {
    this.opened.update((opened) => (isOpen ? documentVersion : opened === documentVersion ? null : opened));
  }

  protected attachAgain({ document_version: documentVersion }: PublishedSbom): void {
    if (this.attaching() !== null) return;
    this.attaching.set(documentVersion);
    this.api.reattachFilesToRelease(this.release().id, documentVersion).pipe(takeUntilDestroyed(this.destroyRef)).subscribe({
      next: (changed) => {
        this.attaching.set(null);
        this.versions.update((versions) => versions && versions.map((version) => (version.document_version === documentVersion ? changed : version)));
      },
      error: (error: unknown) => {
        this.attaching.set(null);
        this.notify.failure('Failed to attach the files', error);
      },
    });
  }

  protected confirmEnablePublicSbomPage(): void {
    const { project, task, reloadOnReleaseChange } = this.context();
    const { id, name } = this.product();
    this.confirm.confirm({
      title: 'Turn on the customer page',
      target: name,
      consequence: `Anyone with the link can view the published SBOMs of ${name}.`,
      confirmLabel: 'Turn on',
      failure: 'Failed to turn on the customer page',
      severity: 'primary',
      action: () => this.api.updateProduct(project, task, id, { public_page: true }),
    }).subscribe(reloadOnReleaseChange);
  }
}
