/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, ElementRef, booleanAttribute, computed, inject, input, model } from '@angular/core';
import { FormsModule } from '@angular/forms';
import type { ProjectLicense } from '@core/models';
import { ButtonComponent, FormFieldComponent, InputDirective } from '@gradient/ui/ui';
import { SpdxLicenseSearchBox } from '@shared/spdx-license-search-box/spdx-license-search-box.component';
import { type AuthorNameAndAddress, joinAuthorNameAndAddress, splitAuthorText } from './author-text';
import type { AnswerPackageDraft } from './question-draft';

let listCount = 0;

@Component({
  selector: 'app-manual-package-list',
  imports: [ButtonComponent, FormFieldComponent, FormsModule, InputDirective, SpdxLicenseSearchBox],
  templateUrl: './manual-package-list.component.html',
  styleUrl: './manual-package-list.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ManualPackageList {
  private readonly host = inject<ElementRef<HTMLElement>>(ElementRef);

  readonly packages = model<AnswerPackageDraft[]>([]);
  readonly customLicenses = input<ProjectLicense[]>([]);
  readonly notDelivered = input(false, { transform: booleanAttribute });
  readonly showPurlAndCpeFields = input(false, { transform: booleanAttribute });
  readonly allowEmptyList = input(false, { transform: booleanAttribute });

  protected readonly listId = `manual-package-list-${listCount++}`;
  protected readonly rows = computed<AnswerPackageDraft[]>(() => (this.packages().length || this.allowEmptyList() ? this.packages() : [{ name: '', version: '' }]));

  protected change(index: number, changes: Partial<AnswerPackageDraft>): void {
    this.packages.set(this.rows().map((row, position) => (position === index ? { ...row, ...changes } : row)));
  }

  protected authorOf({ author, typedAuthor }: AnswerPackageDraft): AuthorNameAndAddress {
    return typedAuthor ?? splitAuthorText(author ?? '');
  }

  protected changeAuthor(index: number, changes: Partial<AuthorNameAndAddress>): void {
    const typedAuthor = { ...this.authorOf(this.rows()[index]), ...changes };
    this.change(index, { typedAuthor, author: joinAuthorNameAndAddress(typedAuthor) });
  }

  protected add(): void {
    this.packages.set([...this.rows(), { name: '', version: '' }]);
    this.focusName(this.packages().length - 1);
  }

  protected remove(index: number): void {
    this.packages.set(this.rows().filter((_, position) => position !== index));
    this.focusName(Math.max(0, index - 1));
  }

  private focusName(index: number): void {
    const target = this.packages().length ? `#${this.listId}-name-${index}` : '.add';
    setTimeout(() => this.host.nativeElement.querySelector<HTMLElement>(target)?.focus());
  }
}
