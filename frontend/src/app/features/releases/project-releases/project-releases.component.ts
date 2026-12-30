/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, inject, signal } from '@angular/core';
import { ActivatedRoute, RouterLink } from '@angular/router';
import { EMPTY, Observable, catchError, tap } from 'rxjs';
import type { ProjectProduct, ReleaseSummary } from '@core/models';
import { injectProject } from '@core/resolvers/project-access.resolver';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import {
  BorderedRowListComponent, ButtonComponent, EntryRowComponent, LoadStateComponent, PageLayoutComponent, RowListColumnHeadingsComponent, type ColumnHeadings,
} from '@gradient/ui/ui';
import { runReloadIntervalWhileTabVisible } from '@shared/paging';
import { getReleaseStateDisplay, isReleaseToFix, publishedDayText } from '@shared/releases';
import { links } from '@shared/routing';
import { plural } from '@shared/text';
import { StatusBadgeComponent } from '@shared/ui';

@Component({
  selector: 'app-project-releases',
  imports: [
    RouterLink,
    BorderedRowListComponent,
    ButtonComponent,
    EntryRowComponent,
    LoadStateComponent,
    PageLayoutComponent,
    RowListColumnHeadingsComponent,
    StatusBadgeComponent,
  ],
  templateUrl: './project-releases.component.html',
  styleUrl: './project-releases.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ProjectReleasesComponent {
  private readonly sbom = inject(SbomApiService);
  private readonly crumbs = inject(BreadcrumbsService);
  private readonly projectAccess = injectProject();

  protected readonly links = links;
  protected readonly project = inject(ActivatedRoute).snapshot.paramMap.get('project') ?? '';
  protected readonly breadcrumb = computed(() => this.crumbs.project(this.project, { label: 'Releases' }));
  protected readonly canEditProducts = computed(() => this.projectAccess()?.permissions.includes('editProducts') ?? false);
  protected readonly products = signal<ProjectProduct[] | null>(null);
  protected readonly loadError = signal<unknown>(null);

  protected readonly columnHeadingsId = 'product-column-headings';
  protected readonly columnHeadings: ColumnHeadings = { name: 'Product', source: 'Task', status: 'Newest release', details: 'Details' };

  protected readonly rows = computed(() => {
    const rows = (this.products() ?? []).map((product) => {
      const newest = this.describeRelease(product, product.newest_release);
      const next = this.describeRelease(product, product.next_release);
      const older = product.older_releases_to_fix;
      return {
        product,
        newest,
        next,
        olderToFix: older ? `${plural(older, 'older release')} to fix` : null,
        needsFix: older > 0 || [product.newest_release, product.next_release].some((release) => release && isReleaseToFix(release, product)),
      };
    });
    return [...rows.filter(({ needsFix }) => needsFix), ...rows.filter(({ needsFix }) => !needsFix)];
  });

  constructor() {
    this.load();
    runReloadIntervalWhileTabVisible(() => this.fetch().pipe(catchError(() => EMPTY)));
  }

  protected load(): void {
    this.loadError.set(null);
    this.fetch().subscribe({ error: (error: unknown) => this.loadError.set(error) });
  }

  private fetch(): Observable<ProjectProduct[]> {
    return this.sbom.listProjectProducts(this.project).pipe(
      tap((products) => {
        this.products.set(products);
        this.loadError.set(null);
      }),
    );
  }

  private describeRelease(product: ProjectProduct, release: ReleaseSummary | null | undefined) {
    return release ? {
      version: release.version,
      link: links.release(this.project, product.task, product.id, release.id),
      status: getReleaseStateDisplay(release, product),
      published: release.published ? {
        day: publishedDayText(release.published),
        details: `SBOM ${release.published.document_version}${release.changed_since_published ? ' · Changed since' : ''}`,
      } : null,
    } : null;
  }
}
