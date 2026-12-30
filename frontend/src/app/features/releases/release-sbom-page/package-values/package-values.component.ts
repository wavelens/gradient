/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, ElementRef, computed, inject, input, linkedSignal, output, signal, viewChild } from '@angular/core';
import { rxResource } from '@angular/core/rxjs-interop';
import type { PackageField, PackageRow, SbomPackageDetails } from '@core/models';
import { SbomApiService } from '@core/services/sbom-api.service';
import { ButtonComponent } from '@gradient/ui/ui';
import { LabelHelpComponent, StatusBadgeComponent } from '@shared/ui';
import { PackageDetails } from '../../package-question-step/package-details.component';
import type { ReleaseAnswerContext } from '../release-answer-context';
import { AddPackageDialog } from './add-package-dialog.component';
import { formatUnknownReason, listEditableValues, missingPackageText } from './editable-package-values';
import { RemovePackageDialog } from './remove-package-dialog.component';
import { type ValueChangeQuestion, buildValueChangeQuestion } from './value-change-question';

const firstShownUsers = 5;
const usersPerStep = 50;

interface OpenPackageDialog {
  type: 'remove' | 'add';
  package: PackageRow;
  details: SbomPackageDetails;
}

@Component({
  selector: 'app-package-values',
  imports: [AddPackageDialog, ButtonComponent, LabelHelpComponent, PackageDetails, RemovePackageDialog, StatusBadgeComponent],
  templateUrl: './package-values.component.html',
  styleUrl: './package-values.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class PackageValuesComponent {
  private readonly api = inject(SbomApiService);

  readonly context = input.required<ReleaseAnswerContext>();
  readonly package = input.required<PackageRow>();
  readonly packages = input.required<PackageRow[]>();
  readonly path = input('');
  readonly isRoot = input(false);
  readonly changeValueQuestion = output<ValueChangeQuestion>();
  readonly packageSelected = output<string>();
  readonly goToFirstOpenQuestion = output<string>();

  private readonly headingElement = viewChild.required<ElementRef<HTMLElement>>('headingElement');
  protected readonly formatUnknownReason = formatUnknownReason;
  readonly dialog = signal<OpenPackageDialog | null>(null);
  private readonly shownUserCount = linkedSignal({ source: () => this.package().id, computation: () => firstShownUsers });

  protected readonly details = rxResource({
    params: () => ({ release: this.context().release, id: this.package().id, packages: this.packages() }),
    stream: ({ params }) => this.api.getReleasePackage(params.release, params.id),
  });
  protected readonly shownDetails = linkedSignal<{ id: string; loaded: SbomPackageDetails | null }, SbomPackageDetails | null>({
    source: () => ({ id: this.package().id, loaded: this.details.hasValue() ? this.details.value() : null }),
    computation: ({ id, loaded }, previous) => loaded ?? (previous?.value?.id === id ? previous.value : null),
  });
  protected readonly values = computed(() => {
    const details = this.shownDetails();
    return details ? listEditableValues(details) : [];
  });
  protected readonly filesAndPaths = computed(() => {
    const details = this.shownDetails();
    return details && (details.store_paths.length || details.file_count) ? { ...details, version: null, declared_license: null, source_url: null } : null;
  });
  private readonly users = computed(() => this.packages().filter(({ depends_on: used }) => used.includes(this.package().id)));
  protected readonly usedBy = computed(() => this.users().slice(0, this.shownUserCount()));
  protected readonly moreUsers = computed(() => this.users().length - this.usedBy().length);

  protected readonly dialogDetails = computed(() => {
    const opened = this.dialog()?.details;
    const shown = this.shownDetails();
    return shown?.id === opened?.id ? shown : opened;
  });
  protected readonly missingPackageText = computed(() => {
    const opened = this.dialog()?.package;
    if (!opened || this.packages().some(({ id }) => id === opened.id)) return null;
    return missingPackageText(opened);
  });

  focusHeading(): void {
    this.headingElement().nativeElement.focus();
  }

  protected openDialog(type: OpenPackageDialog['type'], details: SbomPackageDetails): void {
    this.dialog.set({ type, package: this.package(), details });
  }

  protected showMoreUsers(): void {
    this.shownUserCount.update((count) => count + usersPerStep);
  }

  protected change(field: PackageField, question: string | null): void {
    this.changeValueQuestion.emit(buildValueChangeQuestion(this.shownDetails()!, field, question, this.context().nameOf));
  }
}
