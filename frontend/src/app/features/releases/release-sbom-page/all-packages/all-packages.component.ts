/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, Injector, afterNextRender, computed, effect, inject, input, linkedSignal, model, output, signal, untracked, viewChild } from '@angular/core';
import { FormsModule } from '@angular/forms';
import type { ReleaseSbomResponse } from '@core/models';
import { findPackageParents, readPathFromRoot } from '@features/evaluations/dependency-tree/dependency-tree-rows';
import { EmptyStateComponent, InputDirective, SelectComponent } from '@gradient/ui/ui';
import { ListDetailLayoutComponent } from '@shared/ui';
import { productPackageId } from '../open-sbom-questions-by-kind';
import { PackageValueChangeComponent } from '../package-values/package-value-change.component';
import { PackageValuesComponent } from '../package-values/package-values.component';
import { type ValueChangeQuestion, buildLicenseChangeQuestion } from '../package-values/value-change-question';
import type { ReleaseAnswerContext } from '../release-answer-context';
import { versionTextOf } from '../row-version-text';
import { LicensePackageFilter } from './license-package-filter.component';
import { type LicenseBarPart, countPackagesWithoutLicense, hasLicenseOfPart, toLicenseParts } from './license-parts';
import { PackageTreeComponent } from './package-tree.component';
import { type PackageTreeRow, buildVisibleTreeRows, configurationGroup, notDeliveredGroup, searchPackages, shortenPath } from './package-tree-rows';
import { type PackageUnknownOrMissingFilter, listMatchedFilterOptionsWithCounts, packageRowMatchCheckByFilter } from './packages-missing-references';

const byName = new Intl.Collator('en', { numeric: true });

@Component({
  selector: 'app-all-packages',
  imports: [EmptyStateComponent, FormsModule, InputDirective, LicensePackageFilter, ListDetailLayoutComponent, PackageTreeComponent, PackageValueChangeComponent, PackageValuesComponent, SelectComponent],
  templateUrl: './all-packages.component.html',
  styleUrl: './all-packages.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class AllPackagesComponent {
  private readonly injector = inject(Injector);

  readonly context = input.required<ReleaseAnswerContext>();
  readonly page = input.required<ReleaseSbomResponse>();
  readonly barColorLicenses = input.required<readonly (string | null)[]>();
  readonly selectedPackageId = model<string | null>(null);
  readonly kindFilter = model<PackageUnknownOrMissingFilter>('all');
  readonly goToFirstOpenQuestion = output<string>();

  protected readonly searchText = signal('');
  protected readonly change = signal<ValueChangeQuestion | null>(null);
  protected readonly showsPanel = signal(false);
  private readonly tree = viewChild(PackageTreeComponent);
  private readonly values = viewChild(PackageValuesComponent);
  private readonly changeForm = viewChild(PackageValueChangeComponent);
  readonly backLabel = computed(() => (!this.showsPanel() ? undefined : this.change() ? 'Back' : 'All packages'));
  readonly savingBlocksBack = computed(() => !!this.change() && this.context().saving());

  private readonly sortedPackages = computed(() => [...this.page().packages].sort((a, b) => byName.compare(a.name, b.name) || byName.compare(a.version ?? '', b.version ?? '')));
  private readonly packagesById = computed(() => new Map(this.page().packages.map((row) => [row.id, row])));
  private readonly parents = computed(() => {
    const packages = this.packagesById();
    return findPackageParents(this.page().roots, (id) => packages.get(id)?.depends_on ?? []);
  });
  protected readonly versionOf = computed(() => versionTextOf(this.page().packages));
  protected readonly licenseParts = computed(() => {
    const { licenses, packages } = this.page();
    return toLicenseParts(licenses, countPackagesWithoutLicense(packages), this.barColorLicenses());
  });
  protected readonly license = linkedSignal<readonly LicenseBarPart[], string | null>({
    source: this.licenseParts,
    computation: (parts, previous) => (parts.some(({ label }) => label === previous?.value) ? previous!.value : null),
  });
  protected readonly licensePart = computed(() => this.licenseParts().find(({ label }) => label === this.license()) ?? null);
  protected readonly filterOptions = computed(() => listMatchedFilterOptionsWithCounts(this.page().packages, this.kindFilter()));
  protected readonly isFiltered = computed(() => !!this.searchText().trim() || !!this.licensePart() || this.kindFilter() !== 'all');

  private readonly openKeys = linkedSignal<readonly string[], ReadonlySet<string>>({
    source: () => this.page().roots,
    computation: (roots, previous) => previous?.value ?? new Set(roots.map((id) => `/${id}`)),
  });
  protected readonly rows = computed<PackageTreeRow[]>(() => {
    if (!this.isFiltered()) {
      return buildVisibleTreeRows({ sortedPackages: this.sortedPackages(), roots: this.page().roots, parents: this.parents(), openKeys: this.openKeys() });
    }
    const part = this.licensePart();
    const isOfKind = packageRowMatchCheckByFilter[this.kindFilter()];
    const found = searchPackages(this.sortedPackages(), this.searchText()).filter((row) => isOfKind(row) && (!part || hasLicenseOfPart(row, part)));
    return found.map((entry, index) => ({
      key: entry.id, depth: 0, heading: entry.name, package: entry, childCount: 0, isOpen: false, position: index + 1, siblingCount: found.length,
    }));
  });
  protected readonly secondLineOf = computed(() => {
    const isFiltered = this.isFiltered();
    return ({ package: entry }: PackageTreeRow) => {
      if (!entry) return '';
      if (isFiltered) return this.pathOf(entry.id);
      return (entry.delivered ? (entry.license ?? 'No license') : entry.creator) ?? '';
    };
  });
  protected readonly selectedPackage = computed(() => this.packagesById().get(this.selectedPackageId() ?? '') ?? null);
  protected readonly selectedPath = computed(() => (this.selectedPackage() ? this.pathOf(this.selectedPackage()!.id) : ''));

  readonly hasOpenDialog = computed(() => !!this.values()?.dialog());

  constructor() {
    effect(() => {
      const isFiltered = this.isFiltered();
      untracked(() => {
        const selected = this.selectedPackageId();
        if (!isFiltered && selected) this.revealInTree(selected);
      });
    });
    effect(() => {
      const first = this.page().roots[0] ?? this.sortedPackages()[0]?.id;
      if (untracked(() => !this.selectedPackage()) && first) this.selectedPackageId.set(first);
    });
  }

  protected toggleRow({ key, isOpen }: PackageTreeRow): void {
    this.openKeys.update((keys) => new Set(isOpen ? [...keys].filter((other) => other !== key) : [...keys, key]));
  }

  protected openPackage(id: string): void {
    this.change.set(null);
    this.selectedPackageId.set(id);
    this.showsPanel.set(true);
    if (!this.isFiltered()) this.revealInTree(id);
    afterNextRender(() => this.values()?.focusHeading(), { injector: this.injector });
  }

  showAllForFilter(filter: PackageUnknownOrMissingFilter): void {
    this.searchText.set('');
    this.license.set(null);
    this.change.set(null);
    this.showsPanel.set(false);
    this.kindFilter.set(filter);
    const firstMatch = this.rows()[0]?.package;
    if (!firstMatch) return;
    this.selectedPackageId.set(firstMatch.id);
    this.tree()?.showPackage(firstMatch.id, false);
  }

  goBack(): void {
    const changeForm = this.changeForm();
    if (changeForm) return changeForm.cancel();
    const id = this.selectedPackageId();
    this.showsPanel.set(false);
    if (id) this.tree()?.showPackage(id, true);
  }

  protected showChange(change: ValueChangeQuestion): void {
    this.change.set(change);
    this.showsPanel.set(true);
  }

  protected closeChange(): void {
    if (this.change()?.question.package === productPackageId) this.showsPanel.set(false);
    this.change.set(null);
    afterNextRender(() => this.values()?.focusHeading(), { injector: this.injector });
  }

  protected changeProductLicense(): void {
    this.showChange(buildLicenseChangeQuestion(this.page(), this.context().nameOf));
  }

  private pathOf(id: string): string {
    const nameOf = this.context().nameOf;
    const { from_product_settings: fromSettings, delivered } = this.packagesById().get(id)!;
    if (!this.parents().has(id) && fromSettings) return configurationGroup;
    if (!this.parents().has(id) && !delivered) return notDeliveredGroup;
    const path = readPathFromRoot(this.parents(), id) ?? [];
    return path.length > 1 ? shortenPath(path.map(nameOf)) : '';
  }

  private revealInTree(id: string): void {
    const openParentKeys = this.listOpenParentKeys(id);
    if (openParentKeys.some((key) => !this.openKeys().has(key))) this.openKeys.update((keys) => new Set([...keys, ...openParentKeys]));
    this.tree()?.showPackage(id, false);
  }

  private listOpenParentKeys(id: string): string[] {
    const row = this.packagesById().get(id);
    if (!row) return [];
    if (row.from_product_settings) return [configurationGroup];
    if (!row.delivered) return [notDeliveredGroup];
    const path = readPathFromRoot(this.parents(), id) ?? [];
    return path.slice(0, -1).map((_, index) => `/${path.slice(0, index + 1).join('/')}`);
  }
}
