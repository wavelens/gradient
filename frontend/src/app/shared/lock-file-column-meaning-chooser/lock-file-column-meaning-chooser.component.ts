/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, effect, inject, input, model, output, signal, untracked } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { FormsModule } from '@angular/forms';
import { ButtonComponent, CheckboxComponent, FormFieldComponent, InputDirective, LoadStateComponent, SelectComponent, TableComponent } from '@gradient/ui/ui';
import { EMPTY, Observable, Subject, catchError, map, of, switchMap, timer } from 'rxjs';
import type { LockColumnMeaning, LockFilePreview, TextLockReadSettings } from '@core/models';
import { apiErrorMessage } from '@core/services/api.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { LockColumnKey, columnMeaningKey, getColumnSaveError, lockFileSummaryLine, splitLockFileRow } from './lock-file-table';

export type ShownLockFile = { release: string; package: string; path: string } | { project: string; sample: File };

type PreviewReply = { preview: LockFilePreview } | { failed: unknown };

const shownLineCount = 50;

@Component({
  selector: 'app-lock-file-column-meaning-chooser',
  imports: [ButtonComponent, CheckboxComponent, FormFieldComponent, FormsModule, InputDirective, LoadStateComponent, SelectComponent, TableComponent],
  templateUrl: './lock-file-column-meaning-chooser.component.html',
  styleUrl: './lock-file-column-meaning-chooser.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class LockFileColumnMeaningChooser {
  private readonly api = inject(SbomApiService);

  readonly file = input.required<ShownLockFile>();
  readonly settings = model<TextLockReadSettings | null>(null);
  readonly useProgram = output<void>();

  protected readonly meanings: { value: LockColumnKey; label: string }[] = [
    { value: 'name', label: 'Name' },
    { value: 'version', label: 'Version' },
    { value: 'name_and_version', label: 'Name and version' },
    { value: 'license', label: 'License' },
    { value: 'creator', label: 'Creator' },
    { value: 'source', label: 'Source' },
    { value: 'checksum', label: 'Checksum' },
    { value: 'ignore', label: 'Ignore' },
  ];
  protected readonly separators = [
    { value: 'whitespace', label: 'Spaces' },
    { value: ',', label: 'Comma' },
    { value: ';', label: 'Semicolon' },
    { value: '\t', label: 'Tab' },
    { value: '|', label: 'Vertical bar' },
    { value: 'other', label: 'Other text' },
  ];

  protected readonly preview = signal<LockFilePreview | null>(null);
  readonly guessedColumnSettings = computed(() => this.preview()?.guess ?? null);
  protected readonly failed = signal<unknown>(null);
  protected readonly reading = signal(false);
  protected readonly otherSeparator = signal(false);
  private readonly requests = new Subject<{ settings: TextLockReadSettings | null; wait: number } | null>();
  private previewedSettings: TextLockReadSettings | null = null;

  protected readonly rows = computed(() => {
    const preview = this.preview();
    const settings = this.settings();
    if (!preview || !settings) return [];
    return preview.lines.slice(0, shownLineCount).map((line, index) => splitLockFileRow(line, index + 1, settings, preview.unread_lines));
  });

  protected readonly columnMeanings = computed(() => {
    const columns = this.settings()?.columns ?? [];
    const width = Math.max(columns.length, ...this.rows().filter(({ kind }) => kind === 'package').map(({ cells }) => cells.length));
    return Array.from({ length: width }, (_, index) => columnMeaningKey(columns[index] ?? 'ignore'));
  });

  protected readonly separatorChoice = computed(() => {
    const separator = this.settings()?.separator;
    if (!separator || separator === 'whitespace') return 'whitespace';
    const isListed = this.separators.some(({ value }) => value === separator.text);
    return isListed && !this.otherSeparator() ? separator.text : 'other';
  });

  protected readonly separatorText = computed(() => {
    const separator = this.settings()?.separator;
    return separator && separator !== 'whitespace' ? separator.text : '';
  });

  protected readonly nameVersionSeparator = computed(() => {
    const joined = this.settings()?.columns.find((column) => typeof column !== 'string');
    return joined ? joined.name_and_version.separator : null;
  });

  protected readonly hasVersionColumn = computed(() => this.columnMeanings().some((key) => key === 'version' || key === 'name_and_version'));

  private readonly columnError = computed(() => {
    const settings = this.settings();
    return settings ? getColumnSaveError(settings) : 'The file is not read yet';
  });

  readonly saveError = computed(() => this.columnError() ?? (this.reading() ? null : this.preview()?.error ?? null));

  protected readonly result = computed(() => {
    const preview = this.preview();
    return preview ? this.saveError() ?? lockFileSummaryLine(preview) : '';
  });

  constructor() {
    this.requests
      .pipe(
        switchMap((request) => (request ? (request.wait ? timer(request.wait) : of(0)).pipe(switchMap(() => this.requestPreview(request.settings))) : EMPTY)),
        takeUntilDestroyed(),
      )
      .subscribe((reply) => this.applyReply(reply));
    effect(() => {
      this.file();
      untracked(() => {
        this.preview.set(null);
        this.reload();
      });
    });
    effect(() => {
      if (this.settings() !== this.previewedSettings) untracked(() => this.reload());
    });
  }

  protected reload(): void {
    const settings = this.settings();
    this.previewedSettings = settings;
    this.updatePreview(settings, 0);
  }

  protected change(changes: Partial<TextLockReadSettings>): void {
    const current = this.settings();
    if (!current) return;
    const settings = { ...current, ...changes };
    this.previewedSettings = settings;
    this.settings.set(settings);
    this.updatePreview(settings, 300);
  }

  protected setMeaning(index: number, key: LockColumnKey): void {
    const before = this.columnMeanings();
    const separator = this.nameVersionSeparator() ?? '@';
    const replaced: LockColumnKey[] = key === 'name_and_version' ? ['name', 'version', key] : key === 'name' || key === 'version' ? [key, 'name_and_version'] : [key];
    const keys = before.map((other, position) => {
      if (position === index) return key;
      if (other === 'ignore' || !replaced.includes(other)) return other;
      return other === key ? before[index] : 'ignore';
    });
    const isFreeText = key === 'license' || key === 'creator';
    if (isFreeText && this.settings()?.separator === 'whitespace' && keys.slice(index + 1).every((other) => other === 'ignore')) keys.length = index + 1;
    const columns = keys.map((other): LockColumnMeaning => (other === 'name_and_version' ? { name_and_version: { separator } } : other));
    this.change({ columns });
  }

  protected setNameVersionSeparator(separator: string): void {
    const columns = this.settings()?.columns ?? [];
    this.change({ columns: columns.map((column) => (typeof column === 'string' ? column : { name_and_version: { separator } })) });
  }

  protected chooseSeparator(choice: string): void {
    this.otherSeparator.set(choice === 'other');
    this.setSeparator(choice === 'whitespace' ? 'whitespace' : { text: choice === 'other' ? '' : choice });
  }

  protected setSeparator(separator: TextLockReadSettings['separator']): void {
    const current = this.settings();
    const preview = this.preview();
    if (!current || !preview) return;
    if (JSON.stringify(separator) === JSON.stringify(preview.guess.separator)) {
      this.change({ separator, columns: preview.guess.columns });
      return;
    }
    const widths = preview.lines.map((line, index) => splitLockFileRow(line, index + 1, { ...current, separator, columns: [] }, []).cells.length);
    const columns = current.columns.slice(0, Math.max(1, ...widths));
    this.change({ separator, columns: columns.length ? columns : ['ignore'] });
  }

  protected setCommentPrefixes(text: string): void {
    this.change({ comment_prefixes: text.split(/\s+/).filter(Boolean) });
  }

  private updatePreview(settings: TextLockReadSettings | null, wait: number): void {
    const serverReadableSettings = settings && !getColumnSaveError(settings) ? settings : null;
    const keepsShownPreview = !serverReadableSettings && !!settings && !!this.preview();
    this.failed.set(null);
    this.reading.set(!keepsShownPreview);
    this.requests.next(keepsShownPreview ? null : { settings: serverReadableSettings, wait });
  }

  private requestPreview(settings: TextLockReadSettings | null): Observable<PreviewReply> {
    const file = this.file();
    const preview =
      'sample' in file
        ? this.api.previewSampleLockFile(file.project, file.sample, settings ?? undefined)
        : this.api.previewLockFile(file.release, { package: file.package, file: file.path, settings });
    return preview.pipe(
      map((reply) => ({ preview: reply })),
      catchError((error: unknown) => of({ failed: apiErrorMessage(error, 'The server did not answer. Try again.') })),
    );
  }

  private applyReply(reply: PreviewReply): void {
    this.reading.set(false);
    if ('failed' in reply) {
      this.failed.set(reply.failed);
      return;
    }
    this.failed.set(null);
    this.preview.set(reply.preview);
    if (this.settings()) return;
    this.previewedSettings = reply.preview.guess;
    this.settings.set(reply.preview.guess);
  }
}
