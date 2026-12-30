/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, ElementRef, Injector, afterNextRender, booleanAttribute, computed, inject, input, model, signal, viewChild } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { FormsModule } from '@angular/forms';
import { Observable, Subscription, of } from 'rxjs';
import type { ChangeLockFileParserRequest, LockFileParser, TextLockReadSettings } from '@core/models';
import { apiErrorMessage } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import {
  BorderedRowListComponent, ButtonComponent, DialogComponent, FormFieldComponent, InputDirective, SelectButtonComponent
} from '@gradient/ui/ui';
import { ConfirmService } from '@shared/confirm';
import { FileChooserComponent, dialogFormChangesSinceOpen, readProgramAsBase64 } from '@shared/forms';
import { LockFileColumnMeaningChooser } from '@shared/lock-file-column-meaning-chooser/lock-file-column-meaning-chooser.component';
import { moveFocusAfterDelete } from '@shared/ui';
import { LockFileReaderPreview } from './lock-file-reader-preview.component';
import { ProjectSbomRowComponent } from './project-sbom-row.component';
import { getFileNamePatternError } from './file-name-pattern-error';

type LockFileReaderMode = 'columns' | 'program' | 'ask';

const maxReaderNameChars = 200;

function getReaderMode(reader: LockFileParser): LockFileReaderMode {
  if (reader.settings) return 'columns';
  return reader.is_wasm ? 'program' : 'ask';
}

function defaultReaderName(mode: LockFileReaderMode, pattern: string, programName: string): string {
  const name = mode === 'columns' ? `Columns of ${pattern}` : mode === 'program' ? programName : pattern;
  return [...name].slice(0, maxReaderNameChars).join('').trim();
}

function describeLockFileReader(reader: LockFileParser): string {
  const mode = getReaderMode(reader);
  const isDefaultName = reader.name === defaultReaderName('columns', reader.file_pattern, '');
  const how = mode === 'ask' ? 'Asked in each release' : isDefaultName ? 'Columns' : reader.name;
  const refusal = reader.compile_refusal_reason && `Not usable: ${reader.compile_refusal_reason}`;
  return [how, reader.pname && `Only in ${reader.pname}`, refusal].filter(Boolean).join(' · ');
}

@Component({
  selector: 'app-lock-file-readers-section',
  imports: [
    FormsModule, BorderedRowListComponent, ButtonComponent, DialogComponent, FileChooserComponent, FormFieldComponent, InputDirective, LockFileColumnMeaningChooser, LockFileReaderPreview, SelectButtonComponent, ProjectSbomRowComponent,
  ],
  templateUrl: './lock-file-readers-section.component.html',
  styleUrl: './lock-file-readers-section.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class LockFileReadersSection {
  private sbom = inject(SbomApiService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  private injector = inject(Injector);
  private destroyRef = inject(DestroyRef);
  private host = inject<ElementRef<HTMLElement>>(ElementRef);

  readonly project = input.required<string>();
  readonly canEdit = input(false, { transform: booleanAttribute });
  readonly readers = model.required<LockFileParser[]>();

  protected readonly describeLockFileReader = describeLockFileReader;
  protected ownReaders = computed(() =>
    this.readers().filter(({ built_in }) => !built_in).sort((a, b) => a.file_pattern.localeCompare(b.file_pattern)));
  protected builtInReaders = computed(() => this.readers().filter(({ built_in }) => built_in));

  protected dialogOpen = signal(false);
  protected editedReader = signal<LockFileParser | null>(null);
  protected filePattern = signal('');
  protected packageName = signal('');
  protected mode = signal<LockFileReaderMode>('columns');
  protected sample = signal<File | null>(null);
  protected columns = signal<TextLockReadSettings | null>(null);
  protected programFile = signal<File | null>(null);
  protected programContent = signal<string | null>(null);
  protected programError = signal<string | null>(null);
  protected checkingProgram = signal(false);
  protected saving = signal(false);
  protected error = signal<string | null>(null);
  private programCheck?: Subscription;
  private columnChooser = viewChild(LockFileColumnMeaningChooser);
  private fileChooser = viewChild(FileChooserComponent);

  protected modes = computed(() => {
    const reader = this.editedReader();
    const savedMode = reader && getReaderMode(reader);
    return [
      { value: 'columns', label: 'Columns' },
      { value: 'program', label: 'Program' },
      ...(!savedMode || savedMode === 'ask' ? [{ value: 'ask', label: 'Ask each time' }] : []),
    ];
  });
  protected sampleFile = computed(() => {
    const sample = this.sample();
    return sample && { project: this.project(), sample };
  });
  protected filePatternError = computed(() => getFileNamePatternError(this.filePattern()));
  protected saveError = computed(() => {
    if (!this.filePattern().trim()) return 'Enter a file name';
    return this.filePatternError() ?? this.getContentError();
  });
  protected readonly changes = dialogFormChangesSinceOpen(() =>
    [this.filePattern(), this.packageName(), this.mode(), this.columns(), this.sample()?.name, this.programFile()?.name]);

  hasUnsavedChanges(): boolean {
    return this.dialogOpen() && this.changes.changed();
  }

  protected open(reader: LockFileParser | null): void {
    this.programCheck?.unsubscribe();
    this.editedReader.set(reader);
    this.filePattern.set(reader?.file_pattern ?? '');
    this.packageName.set(reader?.pname ?? '');
    this.mode.set(reader ? getReaderMode(reader) : 'columns');
    this.columns.set(reader?.settings ?? null);
    this.sample.set(null);
    this.programFile.set(null);
    this.programContent.set(null);
    this.programError.set(null);
    this.checkingProgram.set(false);
    this.error.set(null);
    this.changes.mark();
    this.dialogOpen.set(true);
  }

  protected switchToProgramUpload(): void {
    this.mode.set('program');
    afterNextRender(() => this.fileChooser()?.focus(), { injector: this.injector });
  }

  protected chooseSample(sample: File | null): void {
    const isUneditedGuess = JSON.stringify(this.columns()) === JSON.stringify(this.columnChooser()?.guessedColumnSettings());
    if (isUneditedGuess && !this.editedReader()?.settings) this.columns.set(null);
    this.sample.set(sample);
    if (sample && !this.filePattern().trim()) this.filePattern.set(sample.name);
  }

  protected async checkWasmBeforeUpload(file: File | null): Promise<void> {
    this.programCheck?.unsubscribe();
    this.programFile.set(file);
    this.programContent.set(null);
    this.programError.set(null);
    this.checkingProgram.set(false);
    if (!file) return;
    this.checkingProgram.set(true);
    const content = await readProgramAsBase64(file).catch((error: Error) => error);
    if (this.programFile() !== file) return;
    if (content instanceof Error) {
      this.checkingProgram.set(false);
      this.programError.set(content.message);
      return;
    }
    this.programCheck = this.sbom.checkLockFileParser(this.project(), content).pipe(takeUntilDestroyed(this.destroyRef)).subscribe({
      next: ({ file_names }) => {
        this.checkingProgram.set(false);
        this.programContent.set(content);
        if (!this.filePattern().trim()) this.filePattern.set(file_names[0] ?? '');
      },
      error: (error: unknown) => {
        this.checkingProgram.set(false);
        this.programError.set(apiErrorMessage(error, 'Failed to check the program.'));
      },
    });
  }

  protected save(): void {
    if (this.saving() || this.saveError()) return;
    this.error.set(null);
    this.saving.set(true);
    this.sendReader().subscribe({
      next: (saved) => {
        this.readers.update((readers) => [...readers.filter(({ id }) => id !== saved.id), saved]);
        this.saving.set(false);
        this.dialogOpen.set(false);
        this.notify.success('Reader saved');
      },
      error: (error: unknown) => {
        this.saving.set(false);
        this.error.set(apiErrorMessage(error, 'Failed to save the reader.'));
      },
    });
  }

  protected delete(reader: LockFileParser): void {
    this.confirm.confirm({
      title: 'Delete reader',
      target: reader.file_pattern,
      consequence: `Releases ask about files named ${reader.file_pattern} again.`,
      confirmLabel: 'Delete',
      failure: 'Failed to delete the reader.',
      action: () => this.sbom.deleteLockFileParser(this.project(), reader.id!),
    }).subscribe(() => {
      const index = this.ownReaders().indexOf(reader);
      this.readers.update((readers) => readers.filter((other) => other !== reader));
      this.notify.success('Reader deleted');
      moveFocusAfterDelete(this.host.nativeElement, index, this.injector);
    });
  }

  private getContentError(): string | null {
    const reader = this.editedReader();
    const isUnchangedMode = !!reader && getReaderMode(reader) === this.mode();
    if (this.mode() === 'columns') {
      if (!this.sample()) return isUnchangedMode ? null : 'Choose a sample file';
      return this.columnChooser()?.saveError() ?? null;
    }
    if (this.mode() === 'ask' || (isUnchangedMode && !this.programFile())) return null;
    if (this.checkingProgram()) return 'The server checks the program';
    return this.programContent() ? null : 'Choose a program';
  }

  private sendReader(): Observable<LockFileParser> {
    const reader = this.editedReader();
    const mode = this.mode();
    const file_pattern = this.filePattern().trim();
    const pname = this.packageName().trim() || null;
    const content: Pick<ChangeLockFileParserRequest, 'settings' | 'wasm'> = {
      ...(mode === 'columns' && JSON.stringify(this.columns()) !== JSON.stringify(reader?.settings) && { settings: this.columns() }),
      ...(mode === 'program' && this.programContent() && { wasm: this.programContent() }),
    };
    const name = defaultReaderName(mode, file_pattern, this.programFile()?.name ?? '');
    if (!reader) return this.sbom.createLockFileParser(this.project(), { name, file_pattern, pname, ...content });

    const savedMode = getReaderMode(reader);
    const hadDefaultName = reader.name === defaultReaderName(savedMode, reader.file_pattern, '');
    const getsNewName = name !== reader.name && (savedMode !== mode || hadDefaultName || !!content.wasm);
    const changes: ChangeLockFileParserRequest = {
      ...(getsNewName && { name }),
      ...(file_pattern !== reader.file_pattern && { file_pattern }),
      ...(pname !== (reader.pname ?? null) && { pname }),
      ...content,
    };
    return Object.keys(changes).length ? this.sbom.updateLockFileParser(this.project(), reader.id!, changes) : of(reader);
  }
}
