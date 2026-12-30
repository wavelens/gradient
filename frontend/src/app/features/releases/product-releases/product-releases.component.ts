/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, ElementRef, Injector, afterNextRender, computed, inject, input, output, signal, viewChildren } from '@angular/core';
import { RouterLink } from '@angular/router';
import type { ProductResponse, ReleaseSummary } from '@core/models';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import {
  BorderedRowListComponent,
  ButtonComponent,
  EmptyStateComponent,
  EntryRowComponent,
  MenuButtonComponent,
  type MenuItem,
} from '@gradient/ui/ui';
import { ConfirmService } from '@shared/confirm';
import type { CreateReleaseInput } from '@shared/evaluation';
import { builtFromText, getReleaseHeading, getReleaseStateDisplay, publishedDayText, releasesToFixText } from '@shared/releases';
import { links } from '@shared/routing';
import { StatusBadgeComponent } from '@shared/ui';
import { ChangedSbomReleasesDialogComponent } from '../changed-sbom-releases-dialog/changed-sbom-releases-dialog.component';
import { ReleaseActionsMenuComponent } from '../release-actions-menu/release-actions-menu.component';
import { ReleaseFixActionsComponent } from '../release-fix-actions.component';
import { type ReleaseUserPermissions, listAllowedRowStateActions, listReleaseStateNotes } from '../release-state-actions';
import { ReleaseStatusDescriptionComponent } from '../release-status-description/release-status-description.component';

@Component({
  selector: 'app-product-releases',
  standalone: true,
  imports: [
    RouterLink,
    BorderedRowListComponent,
    ButtonComponent,
    EmptyStateComponent,
    EntryRowComponent,
    MenuButtonComponent,
    StatusBadgeComponent,
    ChangedSbomReleasesDialogComponent,
    ReleaseActionsMenuComponent,
    ReleaseFixActionsComponent,
    ReleaseStatusDescriptionComponent,
  ],
  templateUrl: './product-releases.component.html',
  styleUrl: './product-releases.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ProductReleasesComponent {
  private sbom = inject(SbomApiService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  private host = inject<ElementRef<HTMLElement>>(ElementRef);
  private injector = inject(Injector);

  project = input.required<string>();
  task = input.required<string>();
  product = input.required<ProductResponse>();
  releases = input.required<readonly ReleaseSummary[]>();
  hasOlder = input(false);
  loadingOlder = input(false);
  access = input.required<ReleaseUserPermissions>();
  columnHeadingsId = input<string>();
  releaseChanged = output<ReleaseSummary>();
  releaseDeleted = output<string>();
  productChanged = output<void>();
  createRelease = output<CreateReleaseInput>();
  showOlder = output<void>();

  protected readonly links = links;
  private actionsMenus = viewChildren(ReleaseActionsMenuComponent);
  protected updatesDialog = signal(false);
  protected releasesToFixLabel = computed(() => releasesToFixText(this.releases(), this.product()));
  protected rows = computed(() => this.releases().map((release) => ({
    release,
    heading: getReleaseHeading(release),
    link: links.release(this.project(), this.task(), this.product().id, release.id),
    builtFrom: builtFromText(release.git_ref ?? (release.version ? null : this.product().next_release_branch), release.commit),
    status: getReleaseStateDisplay(release, this.product()),
    hasNotes: listReleaseStateNotes(release, this.product()).some(({ text }) => text),
    hasFixButton: !!listAllowedRowStateActions(release, this.product(), this.access()).length,
    published: release.published && { day: publishedDayText(release.published), documentVersion: release.published.document_version },
  })));
  protected menuItems = computed<MenuItem[]>(() => {
    if (!this.access().canEditProducts) return [];
    const { managed, name, has_published_sbom: published } = this.product();
    const disabledReason = managed ? 'Managed by configuration' : published ? 'Published SBOMs must be kept' : null;
    return [
      ...(this.releases().length ? [{ label: 'Read again', icon: 'refresh', command: () => this.readAgain() }] : []),
      ...(published ? [{ label: 'Publish updates', icon: 'publish', command: () => this.updatesDialog.set(true) }] : []),
      { separator: true },
      { label: 'Delete product', icon: 'delete', danger: true, disabledReason, command: () => this.deleteAfterConfirmation(name) },
    ].slice(this.releases().length ? 0 : 1);
  });

  protected openUseAnotherBuildDialog(release: string): void {
    this.actionsMenus().find((menu) => menu.release().id === release)?.openUseAnotherBuildDialog();
  }

  protected focusReleaseLink(release: string): void {
    afterNextRender(() => {
      if (![document.body, document.getElementById('main-content')].includes(document.activeElement as HTMLElement)) return;
      const index = this.releases().findIndex(({ id }) => id === release);
      this.host.nativeElement.querySelectorAll('gr-entry-row')[index]?.querySelector('a')?.focus();
    }, { injector: this.injector });
  }

  protected requestNewRelease(): void {
    this.createRelease.emit({ project: this.project(), task: this.task(), product: this.product().id });
  }

  private readAgain(): void {
    this.sbom.collectProduct(this.product().id).subscribe({
      next: () => this.productChanged.emit(),
      error: (error: unknown) => this.notify.failure('Failed to read the releases again', error),
    });
  }

  private deleteAfterConfirmation(name: string): void {
    this.confirm.confirm({
      title: 'Delete product',
      target: name,
      consequence: 'All its releases and its settings are deleted. The answers of the project stay.',
      confirmLabel: 'Delete product',
      failure: 'Failed to delete the product.',
      isIrreversible: true,
      action: () => this.sbom.deleteProduct(this.project(), this.task(), this.product().id),
    }).subscribe(() => {
      this.notify.success('Product deleted');
      this.productChanged.emit();
    });
  }
}
