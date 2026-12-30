/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { NG_VALUE_ACCESSOR, ControlValueAccessor } from '@angular/forms';
import { Component, booleanAttribute, computed, forwardRef, input, signal, ChangeDetectionStrategy } from '@angular/core';

let nextCheckboxId = 0;

@Component({
  selector: 'gr-checkbox',
  standalone: true,
  template: `
    <input
      type="checkbox"
      class="gr-checkbox__input"
      [id]="resolvedId()"
      [checked]="checked()"
      [disabled]="isDisabled()"
      [required]="required()"
      (change)="onToggle($event)"
      (blur)="onTouched()"
    />
    @if (label()) {
      <label class="gr-checkbox__label" [class.is-dimmed]="dimLabelWhenDisabled() && isDisabled()" [attr.for]="resolvedId()">{{ label() }}<ng-content /></label>
    }
  `,
  styleUrl: './checkbox.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
  providers: [
    { provide: NG_VALUE_ACCESSOR, useExisting: forwardRef(() => CheckboxComponent), multi: true },
  ],
})
export class CheckboxComponent implements ControlValueAccessor {
  inputId = input('');
  label = input('');
  binary = input(true, { transform: booleanAttribute });
  required = input(false, { transform: booleanAttribute });
  dimLabelWhenDisabled = input(false, { transform: booleanAttribute });

  // A label only toggles the box it is bound to, so a caller that gives no id
  // still gets one rather than an inert `for=""`.
  private readonly fallbackId = `gr-checkbox-${nextCheckboxId++}`;
  protected resolvedId = computed(() => this.inputId() || this.fallbackId);

  protected checked = signal(false);
  protected isDisabled = signal(false);
  private onChange: (value: boolean) => void = () => {};
  protected onTouched: () => void = () => {};

  writeValue(value: boolean): void {
    this.checked.set(!!value);
  }

  registerOnChange(fn: (value: boolean) => void): void {
    this.onChange = fn;
  }

  registerOnTouched(fn: () => void): void {
    this.onTouched = fn;
  }

  setDisabledState(disabled: boolean): void {
    this.isDisabled.set(disabled);
  }

  protected onToggle(event: Event): void {
    const next = (event.target as HTMLInputElement).checked;
    this.checked.set(next);
    this.onChange(next);
  }
}
