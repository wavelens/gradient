/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, ElementRef, booleanAttribute, computed, forwardRef, input, signal, viewChild, viewChildren, ChangeDetectionStrategy } from '@angular/core';
import { ControlValueAccessor, NG_VALUE_ACCESSOR } from '@angular/forms';
import { getNextOptionIndexForKey } from '../next-option-index-for-key';
import { scrollActiveLinkToMiddleAfterRenderAndResize } from '../scroll-active-link-to-middle';

/// Switches what a panel shows: separate tabs, one of them current. Distinct
/// from gr-select-button, which is a joined control for a form field.
@Component({
  selector: 'gr-tab-switch',
  standalone: true,
  templateUrl: './tab-switch.component.html',
  styleUrl: './tab-switch.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
  providers: [
    { provide: NG_VALUE_ACCESSOR, useExisting: forwardRef(() => TabSwitchComponent), multi: true },
  ],
})
export class TabSwitchComponent implements ControlValueAccessor {
  options = input<readonly unknown[]>([]);
  optionLabel = input('label');
  optionValue = input('value');
  optionColor = input<string>();
  ariaLabel = input<string>();
  underlineTabs = input(false, { transform: booleanAttribute });

  protected value = signal<unknown>(null);
  protected isDisabled = signal(false);

  private tabListElement = viewChild.required<ElementRef<HTMLElement>>('tabList');
  private tabButtonElements = viewChildren<ElementRef<HTMLElement>>('tab');
  private selectedTabElement = computed(() => {
    const selectedIndex = this.options().findIndex((option) => this.isSelected(option));
    return (this.underlineTabs() && this.tabButtonElements()[selectedIndex]?.nativeElement) || null;
  });

  constructor() {
    scrollActiveLinkToMiddleAfterRenderAndResize(this.selectedTabElement, () => this.tabListElement().nativeElement, this.options);
  }

  private onChange: (value: unknown) => void = () => {};
  protected onTouched: () => void = () => {};

  writeValue(value: unknown): void {
    this.value.set(value ?? null);
  }

  registerOnChange(fn: (value: unknown) => void): void {
    this.onChange = fn;
  }

  registerOnTouched(fn: () => void): void {
    this.onTouched = fn;
  }

  setDisabledState(disabled: boolean): void {
    this.isDisabled.set(disabled);
  }

  protected labelOf(option: unknown): string {
    return String((option as Record<string, unknown>)?.[this.optionLabel()] ?? option);
  }

  protected colorOf(option: unknown): string | null {
    const key = this.optionColor();
    return key ? ((option as Record<string, string>)[key] ?? null) : null;
  }

  protected valueOf(option: unknown): unknown {
    const key = this.optionValue();
    return key && option && typeof option === 'object'
      ? (option as Record<string, unknown>)[key]
      : option;
  }

  protected isSelected(option: unknown): boolean {
    return this.valueOf(option) === this.value();
  }

  protected getFocusableTabIndex(): number {
    return Math.max(0, this.options().findIndex((option) => this.isSelected(option)));
  }

  protected selectAndFocusTabOnTabListKeydown(event: KeyboardEvent): void {
    const next = getNextOptionIndexForKey(event.key, this.getFocusableTabIndex(), this.options().length);
    if (next === undefined || this.isDisabled()) return;
    event.preventDefault();
    this.pick(this.options()[next]);
    const tabs = (event.currentTarget as HTMLElement).querySelectorAll<HTMLElement>('[role=tab]');
    tabs[next]?.focus();
  }

  protected pick(option: unknown): void {
    const next = this.valueOf(option);
    this.value.set(next);
    this.onChange(next);
    this.onTouched();
  }
}
