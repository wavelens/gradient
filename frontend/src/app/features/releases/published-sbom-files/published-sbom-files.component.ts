/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { NgTemplateOutlet } from '@angular/common';
import { ChangeDetectionStrategy, Component, DestroyRef, ElementRef, Injector, afterNextRender, computed, effect, inject, signal } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { Meta, Title } from '@angular/platform-browser';
import { ActivatedRoute } from '@angular/router';
import { switchMap } from 'rxjs';
import type { CustomerPage, PublishedSbomRelease, SbomFileFormat } from '@core/models';
import { docsUrl } from '@core/docs';
import { apiPath, appendQueryParams } from '@core/services/api-path';
import { ApiError } from '@core/services/api.service';
import { AuthService } from '@core/services/auth.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { environment } from '@environments/environment';
import {
  BorderedRowListComponent, ButtonComponent, CopyFieldComponent, EmptyStateComponent, FormFieldComponent, LoadStateComponent,
  PageLayoutComponent,
} from '@gradient/ui/ui';
import { saveFile } from '@shared/download';
import { monthDay, plural, serverTime } from '@shared/text';
import { LabelHelpComponent, StatusBadgeComponent } from '@shared/ui';

const statusCodesOfUnavailablePage = new Set([400, 404]);

function contactLinkTarget(contact: string): string | null {
  if (/^https?:\/\//i.test(contact)) return contact;
  return /^[^\s@:<>]+@[^\s@:<>]+$/.test(contact) ? `mailto:${contact}` : null;
}

@Component({
  selector: 'app-published-sbom-files',
  imports: [
    BorderedRowListComponent, ButtonComponent, CopyFieldComponent, EmptyStateComponent, FormFieldComponent, LabelHelpComponent, LoadStateComponent,
    NgTemplateOutlet, PageLayoutComponent, StatusBadgeComponent,
  ],
  templateUrl: './published-sbom-files.component.html',
  styleUrl: './published-sbom-files.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class PublishedSbomFilesComponent {
  private sbom = inject(SbomApiService);
  private auth = inject(AuthService);
  private notify = inject(NotifyService);
  private injector = inject(Injector);
  private destroyRef = inject(DestroyRef);
  private host = inject<ElementRef<HTMLElement>>(ElementRef);
  private readonly product = inject(ActivatedRoute).snapshot.paramMap.get('id') ?? '';

  protected readonly signatureCheckDocsUrl = docsUrl('guides/cyber-resilience-act/#signature-check');
  protected readonly plural = plural;
  protected readonly formats: { format: SbomFileFormat; label: string; signatureOf: (release: PublishedSbomRelease) => string | null | undefined }[] = [
    { format: 'cyclonedx', label: 'CycloneDX', signatureOf: (release) => release.cyclonedx_signature },
    { format: 'spdx', label: 'SPDX', signatureOf: (release) => release.spdx_signature },
  ];
  protected page = signal<CustomerPage | null>(null);
  protected isPublicPageUnavailable = signal(false);
  protected loadFailed = signal(false);
  protected loadingOlderAfter = signal<string | null>(null);
  protected olderFailed = signal(false);
  protected releasesWithOpenSignature = signal<ReadonlySet<string>>(new Set());

  protected title = computed(() => this.page()?.product ?? (this.isPublicPageUnavailable() ? 'Page Not Found' : 'Published SBOMs'));
  protected otherReleases = computed(() => this.page()?.releases.slice(1) ?? []);
  protected contact = computed(() => {
    const text = this.page()?.security_contact;
    return text ? { text, link: contactLinkTarget(text) } : null;
  });

  constructor() {
    const meta = inject(Meta);
    const browserTitle = inject(Title);
    meta.updateTag({ name: 'robots', content: 'noindex' });
    this.destroyRef.onDestroy(() => meta.removeTag('name="robots"'));
    effect(() => browserTitle.setTitle([this.title(), this.page()?.company].filter(Boolean).join(' · ')));
    this.load();
  }

  protected load(): void {
    this.loadFailed.set(false);
    this.auth.initialized$.pipe(
      switchMap(() => this.sbom.getCustomerPage(this.product)),
      takeUntilDestroyed(this.destroyRef),
    ).subscribe({
      next: (page) => this.page.set(page),
      error: (error: unknown) => {
        const isUnavailable = error instanceof ApiError && statusCodesOfUnavailablePage.has(error.status);
        this.isPublicPageUnavailable.set(isUnavailable);
        this.loadFailed.set(!isUnavailable);
      },
    });
  }

  protected showOlder(): void {
    const page = this.page();
    const oldest = page?.releases.at(-1);
    if (!page || !oldest || this.loadingOlderAfter()) return;
    this.loadingOlderAfter.set(oldest.id);
    this.olderFailed.set(false);
    this.sbom.getCustomerPage(this.product, oldest.id).pipe(takeUntilDestroyed(this.destroyRef)).subscribe({
      next: (older) => {
        this.loadingOlderAfter.set(null);
        this.page.set({ ...older, releases: [...page.releases, ...older.releases] });
        this.focusOlderRelease(page.releases.length - 1);
      },
      error: () => {
        this.loadingOlderAfter.set(null);
        this.olderFailed.set(true);
      },
    });
  }

  protected copyPublicKey(key: string): void {
    void this.notify.copyToClipboard(key, 'PGP key for security reports');
  }

  protected savePublicKey(key: string): void {
    saveFile(new Blob([key], { type: 'application/pgp-keys' }), 'pgp-key-security-reports.asc');
  }

  protected toggleSignature(release: string): void {
    this.releasesWithOpenSignature.update((open) => new Set(open.has(release) ? [...open].filter((id) => id !== release) : [...open, release]));
  }

  protected buildSbomDownloadUrl(release: PublishedSbomRelease, format: SbomFileFormat, extension: '' | '.sig' = ''): string {
    const path = apiPath`published-sboms/${this.product}/${release.version}/${format + extension}`;
    return `${environment.apiUrl}/${appendQueryParams(path, { document_version: release.document_version })}`;
  }

  protected publishedDate(release: PublishedSbomRelease): string {
    const date = `${monthDay(release.published_at)}, ${serverTime(release.published_at).getFullYear()}`;
    return release.document_version > 1 ? `Updated ${date}` : date;
  }

  private focusOlderRelease(index: number): void {
    afterNextRender(() => this.host.nativeElement.querySelectorAll<HTMLElement>('.other-release-version')[index]?.focus(), { injector: this.injector });
  }
}
