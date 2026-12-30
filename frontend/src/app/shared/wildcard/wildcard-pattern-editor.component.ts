/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, ElementRef, Injector, afterNextRender, booleanAttribute, computed, forwardRef, inject, input, output, signal, viewChildren } from '@angular/core';
import { ControlValueAccessor, NG_VALUE_ACCESSOR } from '@angular/forms';
import { ButtonComponent, IconComponent, InputDirective } from '@gradient/ui/ui';
import { WildcardPattern, parseWildcardPatterns, patternsToWildcard } from './wildcard';
import { patternError } from './wildcard-error';

interface PatternRow extends WildcardPattern {
  id: number;
}

@Component({
  selector: 'app-wildcard-pattern-editor',
  standalone: true,
  imports: [ButtonComponent, IconComponent, InputDirective],
  templateUrl: './wildcard-pattern-editor.component.html',
  styleUrl: './wildcard-pattern-editor.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
  providers: [{ provide: NG_VALUE_ACCESSOR, useExisting: forwardRef(() => WildcardPatternEditorComponent), multi: true }],
})
export class WildcardPatternEditorComponent implements ControlValueAccessor {
  inputId = input('');
  selectsAttributes = input(false, { transform: booleanAttribute });
  patternInputEnter = output();

  private nextId = 0;
  protected rows = signal<PatternRow[]>([this.row({ path: '', excluded: false })]);
  protected inputIdRowIndex = computed(() => Math.max(0, this.rows().findIndex((row) => this.invalid(row))));
  protected patternListHint = computed(() => {
    const keys = this.rows().map((row) => (row.path.trim() ? `${row.excluded ? '!' : ''}${row.path.trim()}` : ''));
    const filled = keys.filter(Boolean);
    if (filled.length && filled.every((key) => key.startsWith('!'))) {
      return this.selectsAttributes() ? 'Exclude patterns alone match nothing. Add an Include pattern.' : 'Skip patterns alone build nothing. Add a Build pattern.';
    }
    const duplicate = keys.findIndex((key, i) => key && keys.indexOf(key) !== i);
    if (duplicate < 0) return null;
    return `Pattern ${duplicate + 1}: duplicate of pattern ${keys.indexOf(keys[duplicate]) + 1}.`;
  });
  protected isDisabled = signal(false);
  private pathInputs = viewChildren<ElementRef<HTMLInputElement>>('pathInput');
  private injector = inject(Injector);

  private onChange: (value: string) => void = () => {};
  protected onTouched: () => void = () => {};

  writeValue(value: string | null): void {
    const parsed = parseWildcardPatterns(value ?? '');
    const patterns = parsed.length ? parsed : [{ path: '', excluded: false }];
    const ids = this.rows().map((row) => row.id);
    this.rows.set(patterns.map((pattern, i) => (i < ids.length ? { ...pattern, id: ids[i] } : this.row(pattern))));
  }

  registerOnChange(fn: (value: string) => void): void {
    this.onChange = fn;
  }

  registerOnTouched(fn: () => void): void {
    this.onTouched = fn;
  }

  setDisabledState(disabled: boolean): void {
    this.isDisabled.set(disabled);
  }

  protected invalid(row: PatternRow): boolean {
    return row.path.trim() !== '' && patternError(`${row.excluded ? '!' : ''}${row.path.trim()}`) !== null;
  }

  protected patternRowButtonLabel(row: PatternRow): string {
    if (this.selectsAttributes()) return row.excluded ? 'Exclude' : 'Include';
    return row.excluded ? 'Skip' : 'Build';
  }

  protected onPathInput(index: number, event: Event): void {
    const field = event.target as HTMLInputElement;
    const keptExcluded = this.rows()[index].excluded;
    const typed = field.value.split(',').map((part, i) => ({
      path: (i === 0 ? part : part.trimStart()).replace(/^\s*!/, ''),
      excluded: (i === 0 && keptExcluded) || part.trimStart().startsWith('!'),
    }));
    if (typed.length > 1) {
      this.replace(index, typed);
      this.focus(index + typed.length - 1);
      return;
    }
    const [{ path, excluded }] = typed;
    if (path !== field.value) field.value = path;
    this.update(index, { path, excluded });
  }

  protected toggleExcluded(index: number): void {
    this.update(index, { excluded: !this.rows()[index].excluded });
  }

  protected add(): void {
    this.rows.update((rows) => [...rows, this.row({ path: '', excluded: false })]);
    this.focus(this.rows().length - 1);
  }

  protected remove(index: number): void {
    if (this.rows().length === 1) {
      this.update(index, { path: '', excluded: false });
      return;
    }
    this.rows.update((rows) => rows.filter((_, i) => i !== index));
    this.emit();
    this.focus(Math.min(index, this.rows().length - 1));
  }

  private update(index: number, change: Partial<WildcardPattern>): void {
    this.rows.update((rows) => rows.map((row, i) => (i === index ? { ...row, ...change } : row)));
    this.emit();
  }

  private replace(index: number, patterns: WildcardPattern[]): void {
    this.rows.update((rows) => [...rows.slice(0, index), ...patterns.map((pattern) => this.row(pattern)), ...rows.slice(index + 1)]);
    this.emit();
  }

  private row(pattern: WildcardPattern): PatternRow {
    return { ...pattern, id: this.nextId++ };
  }

  private emit(): void {
    this.onChange(patternsToWildcard(this.rows()));
  }

  private focus(index: number): void {
    afterNextRender(() => this.pathInputs()[index]?.nativeElement.focus(), { injector: this.injector });
  }
}
