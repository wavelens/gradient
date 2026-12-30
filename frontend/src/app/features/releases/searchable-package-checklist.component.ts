/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, ElementRef, Injector, afterNextRender, computed, inject, input, model, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { ButtonComponent, CheckboxComponent, InputDirective } from '@gradient/ui/ui';
import { getEntryPointParentPath, getEntryPointShortName } from '@features/tasks/task-detail/entry-point-groups';

export const entryCountBeforeShowAll = 8;

export interface ChecklistPackage {
  name: string;
  unavailable?: string;
  note?: string;
}

@Component({
  selector: 'app-searchable-package-checklist',
  standalone: true,
  imports: [FormsModule, ButtonComponent, CheckboxComponent, InputDirective],
  template: `
    <fieldset>
      <legend>Packages</legend>
      @if (isSearchable()) {
        <input grInput id="package-search" type="search" placeholder="Search packages" aria-label="Search packages" autocomplete="off"
               [ngModel]="search()" (ngModelChange)="search.set($event)" />
      }
      <div class="package-list">
        @for (group of packagesBySharedPath(); track group.path) {
          <div class="gr-checkbox-list" [attr.role]="group.path ? 'group' : null" [attr.aria-label]="group.path || null">
            @if (group.path) {
              <p class="mono">{{ group.path }}</p>
            }
            @for (row of group.packages; track row.name) {
              <gr-checkbox [dimLabelWhenDisabled]="!!row.unavailable" label=" " [ngModel]="selected().includes(row.name)" (ngModelChange)="select(row.name, $event)"
                           [disabled]="disabled() || !!row.unavailable" [title]="row.name">
                <span class="package-name">{{ row.shortName }}</span>
                @if (row.unavailable ?? row.note; as note) {
                  &ngsp;<span class="package-note">{{ note }}</span>
                }
              </gr-checkbox>
            }
          </div>
        } @empty {
          <p>No matching packages</p>
        }
      </div>
      @if (isSearchable()) {
        <div class="package-count">
          <p role="status">{{ selected().length }} of {{ packages().length }} selected</p>
          @if (shownPackages().length < packagesMatchingSearch().length) {
            <button grButton type="button" text size="small" icon="expand_more" [label]="'Show all ' + packagesMatchingSearch().length" (click)="showAllPackages()"></button>
          }
        </div>
      }
    </fieldset>
  `,
  styleUrl: './searchable-package-checklist.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class SearchablePackageChecklistComponent {
  private element = inject<ElementRef<HTMLElement>>(ElementRef);
  private injector = inject(Injector);

  packages = input.required<readonly ChecklistPackage[]>();
  selected = model<string[]>([]);
  disabled = input(false);

  protected search = signal('');
  protected isSearchable = computed(() => this.packages().length > entryCountBeforeShowAll);
  private allPackagesVisible = signal(false);
  private toggledPackageNames = signal<ReadonlySet<string>>(new Set());
  protected packagesMatchingSearch = computed(() => {
    const term = this.search().trim().toLowerCase();
    return this.packages().filter(({ name }) => name.toLowerCase().includes(term));
  });
  protected shownPackages = computed(() => (this.allPackagesVisible() ? this.packagesMatchingSearch() : this.pickShortListPackages(this.packagesMatchingSearch())));
  protected packagesBySharedPath = computed(() => {
    const shown = this.shownPackages()
      .map((row) => ({ ...row, shortName: getEntryPointShortName(row.name), path: getEntryPointParentPath(row.name) }));
    return [...new Set(shown.map(({ path }) => path))].map((path) => ({ path, packages: shown.filter((row) => row.path === path) }));
  });

  protected showAllPackages(): void {
    const alreadyShown = new Set(this.shownPackages().map(({ name }) => name));
    this.allPackagesVisible.set(true);
    const firstNew = this.packagesBySharedPath().flatMap((group) => group.packages).findIndex(({ name, unavailable }) => !this.disabled() && !unavailable && !alreadyShown.has(name));
    afterNextRender(() => {
      const root = this.element.nativeElement;
      (root.querySelectorAll<HTMLInputElement>('gr-checkbox input')[firstNew] ?? root.querySelector<HTMLInputElement>('input[type=search]'))?.focus();
    }, { injector: this.injector });
  }

  protected select(name: string, ticked: boolean): void {
    this.toggledPackageNames.update((names) => new Set(names).add(name));
    this.selected.update((names) => (ticked ? [...names, name] : names.filter((other) => other !== name)));
  }

  private pickShortListPackages(packages: readonly ChecklistPackage[]): ChecklistPackage[] {
    const toggled = this.toggledPackageNames();
    const rank = ({ name }: ChecklistPackage) => (toggled.has(name) ? 0 : this.selected().includes(name) ? 1 : 2);
    const toggledCount = packages.filter(({ name }) => toggled.has(name)).length;
    const picked = new Set([...packages].sort((a, b) => rank(a) - rank(b)).slice(0, Math.max(entryCountBeforeShowAll, toggledCount)));
    return packages.filter((row) => picked.has(row));
  }
}
