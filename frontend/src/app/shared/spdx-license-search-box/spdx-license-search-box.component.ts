/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, effect, inject, input, model, output, signal, untracked, viewChild } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { AutoCompleteComponent, FormFieldComponent } from '@gradient/ui/ui';
import { type KnownLicenses, normalizeLicenseExpression, searchLicenseExceptionsByText, searchLicensesByText } from './license-expression-parser';
import { LicenseListsLoader } from './license-lists-loader';

const createOwnLicense = 'create own license';
let boxCount = 0;

@Component({
  selector: 'app-spdx-license-search-box',
  imports: [AutoCompleteComponent, FormFieldComponent, FormsModule],
  templateUrl: './spdx-license-search-box.component.html',
  styleUrl: './spdx-license-search-box.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
  host: { '(focusout)': 'left.set(true)' },
})
export class SpdxLicenseSearchBox {
  readonly expression = model('');
  readonly typedText = model('');
  readonly customLicenses = input<KnownLicenses['custom']>([]);
  readonly canCreateCustomLicense = input(true, { transform: booleanAttribute });
  readonly label = input('License');
  readonly error = input('');
  readonly createCustomLicense = output<string>();

  protected readonly inputId = `spdx-license-search-box-${boxCount++}`;
  protected readonly left = signal(false);
  private readonly loader = inject(LicenseListsLoader);
  private readonly autocomplete = viewChild.required(AutoCompleteComponent);

  protected readonly known = computed<KnownLicenses | null>(() => {
    const lists = this.loader.lists();
    return lists && { ...lists, custom: this.customLicenses() };
  });

  private readonly checked = computed(() => {
    const known = this.known();
    return known ? normalizeLicenseExpression(this.typedText(), known) : { expression: this.typedText().trim() };
  });

  private readonly lastLicense = computed(() => /[^\s()]*$/.exec(this.typedText())?.[0] ?? '');

  protected readonly suggestions = computed(() => {
    const known = this.known();
    const search = this.lastLicense();
    const { expression } = this.checked();
    if (!known || (!search && !expression?.endsWith(')'))) return [];
    const before = this.typedText().slice(0, this.typedText().length - search.length);
    const found = /\swith\s+$/i.test(before)
      ? searchLicenseExceptionsByText(search, known)
      : [...searchLicensesByText(this.typedText(), known), ...(before.trim() ? searchLicensesByText(search, known) : [])];
    const options = found.map(({ id, name }) => ({ label: `${before}${id}`, value: `${before}${id}`, textBelowLabel: name }));
    const typed = expression && options.find(({ value }) => value.toLowerCase() === expression.toLowerCase());
    const singleLicenseNameOption = before.trim() || !typed ? {} : { textBelowLabel: typed.textBelowLabel };
    const licenses = expression ? [{ ...singleLicenseNameOption, label: expression, value: expression }, ...options.filter((option) => option !== typed)] : options;
    return this.canCreateCustomLicense() ? [...licenses, { label: 'Create your own license', value: createOwnLicense }] : licenses;
  });

  protected readonly wrongPart = computed(() => {
    const { invalid } = this.checked();
    if (!invalid || !this.left()) return null;
    const text = this.typedText();
    return { before: text.slice(0, invalid.start), text: text.slice(invalid.start, invalid.end), after: text.slice(invalid.end) };
  });

  protected readonly errorText = computed(() => {
    const wrong = this.wrongPart()?.text;
    if (!wrong) return this.error() || (this.loader.failed() ? 'Failed to load the license list' : '');
    if (/^([()]|and|or|with)$/i.test(wrong)) return `"${wrong}" is in the wrong place`;
    return `"${wrong}" is not a known license`;
  });

  constructor() {
    this.loader.load();
    effect(() => {
      const expression = this.expression();
      untracked(() => {
        if (expression && expression !== this.checked().expression) this.typedText.set(expression);
      });
    });
    effect(() => this.expression.set(this.checked().expression ?? ''));
  }

  protected change(text: string): void {
    if (text === createOwnLicense) {
      this.autocomplete().writeValue(this.typedText());
      this.createCustomLicense.emit(this.typedText().trim());
      return;
    }
    this.left.set(false);
    this.typedText.set(text);
  }
}
