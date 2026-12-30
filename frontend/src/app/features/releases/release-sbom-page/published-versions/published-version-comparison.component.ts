/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, effect, inject, input, linkedSignal, model, output, signal, untracked } from '@angular/core';
import { FormsModule } from '@angular/forms';
import type { PublishedSbom, PublishedSbomChanges, PublishedSbomVersion, ReleaseSummary } from '@core/models';
import { SbomApiService } from '@core/services/sbom-api.service';
import { FormFieldComponent, LoadStateComponent, SelectComponent } from '@gradient/ui/ui';
import { PublishedVersionChanges } from './published-version-changes.component';
import { changesSinceLabel, formatChangeCounts, formatPublishedVersionLabel, getSbomChangeCounts } from './sbom-changes-texts';

const storedComparisonValue = 'stored-comparison';

@Component({
  selector: 'app-published-version-comparison',
  imports: [FormFieldComponent, FormsModule, LoadStateComponent, PublishedVersionChanges, SelectComponent],
  templateUrl: './published-version-comparison.component.html',
  styleUrl: './published-version-comparison.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class PublishedVersionComparison {
  private readonly api = inject(SbomApiService);

  readonly release = input.required<ReleaseSummary>();
  readonly version = input.required<PublishedSbom>();
  readonly productVersions = input.required<PublishedSbomVersion[]>();
  readonly productSbomsLoadError = input<unknown>(null);
  readonly open = model(false);
  readonly publishedSbomsRetryRequested = output<void>();

  protected readonly selectedId = signal<string | null>(null);
  protected readonly attempt = signal(0);

  protected readonly selectId = computed(() => `compared-version-${this.version().document_version}`);
  protected readonly otherVersions = computed(() =>
    this.productVersions().filter(({ version, document_version: number }) => version !== this.release().version || number !== this.version().document_version));
  protected readonly options = computed(() => {
    const { previous_release_version: previousRelease, document_version: number } = this.version();
    const stored = this.defaultId() === storedComparisonValue ? [{ value: storedComparisonValue, label: previousRelease ?? `SBOM ${number - 1}` }] : [];
    const others = this.otherVersions().map((other) => ({ value: other.id, label: formatPublishedVersionLabel(other, this.productVersions()) }));
    return others.length ? [...stored, ...others] : [];
  });

  private readonly defaultId = computed(() => {
    const { changes, previous_release_version: previousRelease, document_version: number, published_at: publishedAt } = this.version();
    if (!changes) return null;
    const isPrevious = (other: PublishedSbomVersion) => (previousRelease
      ? other.version === previousRelease && other.published_at <= publishedAt
      : other.version === this.release().version && other.document_version === number - 1);
    return this.otherVersions().find(isPrevious)?.id ?? storedComparisonValue;
  });
  protected readonly comparedSbomId = computed(() => this.options().find(({ value }) => value === this.selectedId())?.value ?? this.defaultId());
  private readonly comparesWithPrevious = computed(() => this.comparedSbomId() === this.defaultId());
  private readonly comparisonRequest = computed(() => {
    const compareTo = this.comparedSbomId();
    return compareTo && !this.comparesWithPrevious() ? { release: this.release().id, version: this.version().document_version, compareTo } : null;
  }, { equal: (before, after) => JSON.stringify(before) === JSON.stringify(after) });
  private readonly requestedChanges = linkedSignal<unknown, PublishedSbomChanges | null>({ source: this.comparisonRequest, computation: () => null });
  protected readonly failed = linkedSignal<unknown, unknown>({ source: this.comparisonRequest, computation: () => null });
  protected readonly changes = computed(() => (this.comparesWithPrevious() ? this.version().changes ?? null : this.requestedChanges()));

  protected readonly hasChangedPackages = computed(() => {
    const changes = this.changes();
    return !!changes && getSbomChangeCounts(changes).length > 0;
  });

  protected readonly summary = computed(() => {
    const changes = this.changes();
    const other = this.otherVersions().find(({ id }) => id === this.comparedSbomId());
    if (this.comparesWithPrevious() ? !changes : !other) return 'Changes since another version';
    const { previous_release_version: previousRelease, document_version: number } = this.version();
    const label = this.comparesWithPrevious() ? changesSinceLabel(previousRelease, number - 1) : `Changes since ${formatPublishedVersionLabel(other!, this.productVersions())}`;
    return changes ? `${label}: ${formatChangeCounts(changes)}` : label;
  });

  constructor() {
    effect((onCleanup) => {
      this.attempt();
      const comparison = this.comparisonRequest();
      if (!comparison || !this.open() || untracked(this.requestedChanges)) return;
      this.failed.set(null);
      const request = this.api.getPublishedSbomChanges(comparison.release, comparison.version, comparison.compareTo).subscribe({
        next: (changes) => this.requestedChanges.set(changes),
        error: (error: unknown) => this.failed.set(error),
      });
      onCleanup(() => request.unsubscribe());
    });
  }

  protected compareAgain(): void {
    this.attempt.update((attempt) => attempt + 1);
  }
}
