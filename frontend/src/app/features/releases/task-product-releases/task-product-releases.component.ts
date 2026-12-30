/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import {
  ChangeDetectionStrategy, Component, DestroyRef, ElementRef, Injector, OnInit, afterNextRender, computed, inject, signal,
} from '@angular/core';
import { ActivatedRoute, RouterLink } from '@angular/router';
import {
  EMPTY, Observable, Subject, Subscription, auditTime, catchError, filter, forkJoin, groupBy, last, map, mergeMap, of, share, switchMap,
} from 'rxjs';
import type { ProductResponse, ReleaseSummary, TagEvaluation, TaskProductsResponse } from '@core/models';
import { injectTaskAccessData } from '@core/resolvers/inject-access';
import { apiPath } from '@core/services/api-path';
import { ApiError } from '@core/services/api.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { type LiveEvent, LiveService, createResyncOnLiveSocketReconnectCallback } from '@core/services/live.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { ButtonComponent, LoadStateComponent, MessageBannerComponent, PageLayoutComponent, RowListColumnHeadingsComponent, type ColumnHeadings } from '@gradient/ui/ui';
import type { CreateReleaseInput } from '@shared/evaluation';
import { reloadOneAtATime } from '@shared/paging';
import { links } from '@shared/routing';
import { UpdatesStoppedWarningComponent } from '@shared/ui';
import { CreateReleaseDialogComponent } from '../create-release-dialog/create-release-dialog.component';
import { ProductReleasesComponent } from '../product-releases/product-releases.component';
import { type ReleaseUserPermissions, listReleaseStateNotes } from '../release-state-actions';
import { buildTaskTriggerAccess } from '../tag-builds';
import { type OlderReleaseRows, fetchOlderReleases, mergeOlderReleases, orderedProductReleases, releasesPerStep } from './release-rows';

interface ReleaseAnswer {
  release: ReleaseSummary;
  request: number;
}

interface TaskReleases {
  request: number;
  answer: TaskProductsResponse;
  older: Map<string, OlderReleaseRows>;
}

const pauseBetweenReloadsInMilliseconds = 300;

@Component({
  selector: 'app-task-product-releases',
  standalone: true,
  imports: [
    RouterLink,
    ButtonComponent,
    LoadStateComponent,
    MessageBannerComponent,
    PageLayoutComponent,
    RowListColumnHeadingsComponent,
    UpdatesStoppedWarningComponent,
    CreateReleaseDialogComponent,
    ProductReleasesComponent,
  ],
  templateUrl: './task-product-releases.component.html',
  styleUrl: './task-product-releases.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class TaskProductReleasesComponent implements OnInit {
  private route = inject(ActivatedRoute);
  private sbom = inject(SbomApiService);
  private live = inject(LiveService);
  private crumbs = inject(BreadcrumbsService);
  private notify = inject(NotifyService);
  private accessData = injectTaskAccessData();
  private host = inject<ElementRef<HTMLElement>>(ElementRef);
  private injector = inject(Injector);

  protected readonly links = links;
  protected readonly project = this.route.snapshot.paramMap.get('project') ?? '';
  protected readonly task = this.route.snapshot.paramMap.get('task') ?? '';
  protected breadcrumb = computed(() => this.crumbs.task(this.project, this.task, { label: 'Releases' }));
  protected canEditProducts = computed(() => this.accessData()?.task.permissions.includes('editProducts') ?? false);
  protected access = computed<ReleaseUserPermissions>(() => ({ canEditProducts: this.canEditProducts(), triggers: buildTaskTriggerAccess(this.accessData()?.task) }));

  protected loadError = signal<unknown>(null);
  protected products = signal<ProductResponse[] | null>(null);
  protected buildingTags = signal<TagEvaluation[]>([]);
  protected liveUpdatesStopped = signal(false);
  protected loadingOlder = signal<ReadonlySet<string>>(new Set());
  protected createInput = signal<CreateReleaseInput | null>(null);
  private older = signal<ReadonlyMap<string, OlderReleaseRows>>(new Map());
  private answers = signal<ReadonlyMap<string, ReleaseAnswer>>(new Map());
  private deletedReleases = signal<ReadonlySet<string>>(new Set());
  private requestCount = 0;
  private shownRequest = 0;
  private reload = new Subject<void>();
  private liveSubscription = new Subscription();

  protected sections = computed(() => (this.products() ?? []).map((product) => {
    const older = this.older().get(product.id);
    return {
      product,
      hasOlder: older ? older.more || older.shown < older.releases.length : product.more_releases,
      releases: orderedProductReleases(product, older)
        .filter(({ id }) => !this.deletedReleases().has(id))
        .map((release) => this.answers().get(release.id)?.release ?? release),
    };
  }));

  protected hasProductRelease = computed(() => this.sections().some(({ releases }) => releases.length));
  protected readonly columnHeadingsId = 'release-column-headings';
  protected columnHeadings = computed<ColumnHeadings>(() => ({
    name: 'Release',
    source: 'Built from',
    status: 'Status',
    details: this.sections().some(({ product, releases }) =>
      releases.some((release) => release.published || listReleaseStateNotes(release, product).length)) ? 'Details' : undefined,
  }));

  constructor() {
    const reloads = this.reload.pipe(
      auditTime(pauseBetweenReloadsInMilliseconds),
      reloadOneAtATime(() => this.fetch()),
    ).subscribe((loaded) => this.show(loaded));
    inject(DestroyRef).onDestroy(() => {
      reloads.unsubscribe();
      this.liveSubscription.unsubscribe();
    });
  }

  ngOnInit(): void {
    this.load();
    this.followLiveUpdates();
  }

  protected load(): void {
    this.loadError.set(null);
    this.fetch().subscribe({ next: (loaded) => this.show(loaded), error: (error: unknown) => this.loadError.set(error) });
  }

  protected reloadAndFollowLiveUpdates(): void {
    this.liveUpdatesStopped.set(false);
    this.reload.next();
    this.followLiveUpdates();
  }

  protected reloadSoon(): void {
    this.reload.next();
  }

  protected openNewRelease(input?: CreateReleaseInput): void {
    this.createInput.set(input ?? { project: this.project, task: this.task });
  }

  protected storeChangedRelease(release: ReleaseSummary): void {
    this.storeAnswerIfNewer([release], ++this.requestCount);
  }

  protected removeRelease(release: string): void {
    const section = this.sections().findIndex(({ releases }) => releases.some(({ id }) => id === release));
    const row = this.sections()[section]?.releases.findIndex(({ id }) => id === release);
    this.deletedReleases.update((deleted) => new Set(deleted).add(release));
    this.reload.next();
    afterNextRender(() => this.focusAfterReleaseDelete(section, row), { injector: this.injector });
  }

  protected showOlder(product: ProductResponse): void {
    const loaded = this.older().get(product.id);
    const shown = (loaded?.shown ?? 0) + releasesPerStep;
    if (loaded && (loaded.releases.length >= shown || !loaded.more)) {
      this.older.update((all) => new Map(all).set(product.id, { ...loaded, shown }));
      return;
    }
    const request = ++this.requestCount;
    this.loadingOlder.update((ids) => new Set(ids).add(product.id));
    const finish = () => this.loadingOlder.update((ids) => new Set([...ids].filter((id) => id !== product.id)));
    this.fetchOlder(product, shown).subscribe({
      next: (rows) => {
        finish();
        this.older.update((all) => new Map(all).set(product.id, rows));
        this.storeAnswerIfNewer(rows.releases, request);
      },
      error: (error: unknown) => {
        finish();
        this.notify.failure('Failed to load older releases', error);
      },
    });
  }

  private focusAfterReleaseDelete(section: number, row: number): void {
    const { nativeElement } = this.host;
    const replacement = nativeElement.querySelectorAll('app-product-releases')[section]?.querySelectorAll('gr-entry-row')[row];
    (replacement?.querySelector<HTMLElement>('button:not(:disabled)') ?? nativeElement.querySelector<HTMLElement>('h1'))?.focus();
  }

  private fetch(): Observable<TaskReleases> {
    const request = ++this.requestCount;
    return this.sbom.getTaskProducts(this.project, this.task).pipe(
      switchMap((answer) => {
        const reloads = answer.products
          .filter(({ id }) => this.older().has(id))
          .map((product) => this.fetchOlder(product, this.older().get(product.id)!.shown).pipe(
            map((rows) => [product.id, rows] as const),
            catchError(() => of([product.id, this.older().get(product.id)!] as const)),
          ));
        const older = reloads.length ? forkJoin(reloads) : of([]);
        return older.pipe(map((rows) => ({ request, answer, older: new Map(rows) })));
      }),
    );
  }

  private fetchOlder(product: ProductResponse, wanted: number): Observable<OlderReleaseRows> {
    return fetchOlderReleases(product, wanted, (before) => this.sbom.getOlderReleases(product.id, before)).pipe(last());
  }

  private show({ request, answer, older }: TaskReleases): void {
    if (request < this.shownRequest) return;
    this.shownRequest = request;
    this.loadError.set(null);
    this.products.set(answer.products);
    this.buildingTags.set(answer.building_tags);
    this.older.update((known) => mergeOlderReleases(answer.products, known, older));
    const releases = [...answer.products.flatMap((product) => product.releases), ...[...older.values()].flatMap((rows) => rows.releases)];
    this.storeAnswerIfNewer(releases, request);
  }

  private storeAnswerIfNewer(releases: readonly ReleaseSummary[], request: number): void {
    this.answers.update((known) => {
      const answers = new Map(known);
      for (const release of releases) {
        if (request >= (answers.get(release.id)?.request ?? 0)) answers.set(release.id, { release, request });
      }
      return answers;
    });
  }

  private followLiveUpdates(): void {
    const events = this.live.connect<LiveEvent>(
      apiPath`tasks/${this.project}/${this.task}/live`,
      createResyncOnLiveSocketReconnectCallback(() => this.reload.next()),
    ).pipe(share());
    const changedRelease = events.pipe(
      filter(({ event }) => event === 'release.state_changed'),
      map(({ content }) => content.release ?? ''),
    );
    this.liveSubscription = new Subscription();
    this.liveSubscription.add(changedRelease.pipe(
      filter((release) => this.answers().has(release)),
      groupBy((release) => release),
      mergeMap((changes) => changes.pipe(
        auditTime(pauseBetweenReloadsInMilliseconds),
        reloadOneAtATime(() => this.reloadRelease(changes.key)),
      )),
    ).subscribe());
    this.liveSubscription.add(changedRelease.pipe(filter((release) => !this.answers().has(release))).subscribe(() => this.reload.next()));
    this.liveSubscription.add(events.subscribe({
      next: ({ event }) => {
        if (event.startsWith('evaluation.') && event !== 'evaluation.activity') this.reload.next();
      },
      complete: () => this.liveUpdatesStopped.set(true),
    }));
  }

  private reloadRelease(id: string): Observable<ReleaseSummary> {
    const request = ++this.requestCount;
    return this.sbom.getRelease(id).pipe(
      map((release) => {
        this.storeAnswerIfNewer([release], request);
        return release;
      }),
      catchError((error: unknown) => {
        if (error instanceof ApiError && error.status === 404) this.reload.next();
        return EMPTY;
      }),
    );
  }
}
