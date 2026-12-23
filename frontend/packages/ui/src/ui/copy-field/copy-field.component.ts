/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, ElementRef, computed, inject, input, signal, ChangeDetectionStrategy, booleanAttribute } from '@angular/core';
import { CommonModule } from '@angular/common';
import { ButtonComponent } from '../button/button.component';
import { InputDirective } from '../input/input.directive';
import { FormFieldComponent } from '../form-field/form-field.component';

@Component({
  selector: 'gr-copy-field',
  standalone: true,
  imports: [CommonModule, ButtonComponent, InputDirective],
  templateUrl: './copy-field.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './copy-field.component.scss',
})
export class CopyFieldComponent {
  value = input.required<string | number>();
  inputId = input<string>();
  label = input<string>();
  mono = input(true, { transform: booleanAttribute });
  inline = input(false, { transform: booleanAttribute });
  multiline = input(false, { transform: booleanAttribute });
  copyLabel = input<string>();
  copiedLabel = input('Copied');

  copied = signal(false);
  copyFailed = signal(false);

  private host = inject<ElementRef<HTMLElement>>(ElementRef);

  private field = inject(FormFieldComponent, { optional: true });
  protected name = computed(() => this.label() ?? (this.inputId() ? undefined : this.field?.label()));
  protected copyButtonAccessibleName = computed(() => {
    const label = this.label() ?? this.field?.label();
    return this.copyLabel() ?? (label ? `Copy ${label}` : 'Copy to clipboard');
  });

  async copy(): Promise<void> {
    this.copyFailed.set(false);
    try {
      await navigator.clipboard.writeText(String(this.value()));
      this.copied.set(true);
      setTimeout(() => this.copied.set(false), 1500);
    } catch {
      this.copyFailed.set(true);
      this.selectText();
    }
  }

  private selectText(): void {
    const field = this.host.nativeElement.querySelector<HTMLInputElement | HTMLTextAreaElement>('input, textarea');
    if (field) {
      field.focus();
      field.select();
      return;
    }
    const code = this.host.nativeElement.querySelector('code');
    if (code) getSelection()?.selectAllChildren(code);
  }
}
