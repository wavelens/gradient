/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, ElementRef, Injector, booleanAttribute, computed, inject, input, model, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import type { ProjectFilePattern } from '@core/models';
import { apiErrorMessage } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import {
  BorderedRowListComponent, ButtonComponent, DialogComponent, FormFieldComponent, InputDirective, SelectComponent
} from '@gradient/ui/ui';
import { ConfirmService } from '@shared/confirm';
import { dialogFormChangesSinceOpen } from '@shared/forms';
import { moveFocusAfterDelete } from '@shared/ui';
import { getFileNamePatternError } from './file-name-pattern-error';
import { ProjectSbomRowComponent } from './project-sbom-row.component';

const fileKinds = [
  { label: 'Executable', executable: true, archive: false },
  { label: 'Archive', executable: false, archive: true },
  { label: 'Executable and archive', executable: true, archive: true },
  { label: 'Neither', executable: false, archive: false },
];

function describeFileKind(pattern: ProjectFilePattern): string {
  return fileKinds.find(({ executable, archive }) => executable === pattern.executable && archive === pattern.archive)!.label;
}

@Component({
  selector: 'app-file-pattern-section',
  imports: [
    FormsModule, BorderedRowListComponent, ButtonComponent, DialogComponent, FormFieldComponent, InputDirective, SelectComponent,
    ProjectSbomRowComponent,
  ],
  templateUrl: './file-pattern-section.component.html',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class FilePatternSection {
  private sbom = inject(SbomApiService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  private injector = inject(Injector);
  private host = inject<ElementRef<HTMLElement>>(ElementRef);

  readonly project = input.required<string>();
  readonly canEdit = input(false, { transform: booleanAttribute });
  readonly filePatterns = model.required<ProjectFilePattern[]>();

  protected readonly fileKindLabels = fileKinds.map(({ label }) => label);
  protected readonly describeFileKind = describeFileKind;
  protected dialogOpen = signal(false);
  protected editedPattern = signal<ProjectFilePattern | null>(null);
  protected pattern = signal('');
  protected kind = signal(fileKinds[0].label);
  protected saving = signal(false);
  protected error = signal<string | null>(null);
  protected patternError = computed(() => getFileNamePatternError(this.pattern()));
  protected saveError = computed(() => (this.pattern().trim() ? this.patternError() : 'Enter a file name'));
  protected readonly changes = dialogFormChangesSinceOpen(() => [this.pattern(), this.kind()]);

  hasUnsavedChanges(): boolean {
    return this.dialogOpen() && this.changes.changed();
  }

  protected open(pattern: ProjectFilePattern | null): void {
    this.editedPattern.set(pattern);
    this.pattern.set(pattern?.file_pattern ?? '');
    this.kind.set(pattern ? describeFileKind(pattern) : fileKinds[0].label);
    this.error.set(null);
    this.changes.mark();
    this.dialogOpen.set(true);
  }

  protected save(): void {
    if (this.saving() || this.saveError()) return;
    const file_pattern = this.pattern().trim();
    const { executable, archive } = fileKinds.find(({ label }) => label === this.kind())!;
    this.error.set(null);
    this.saving.set(true);
    const request = this.editedPattern()
      ? this.sbom.updateFilePattern(this.project(), file_pattern, { executable, archive })
      : this.sbom.createFilePattern(this.project(), { file_pattern, executable, archive });
    request.subscribe({
      next: (saved) => {
        this.filePatterns.update((patterns) =>
          [...patterns.filter((pattern) => pattern.file_pattern !== saved.file_pattern), saved].sort((a, b) => a.file_pattern.localeCompare(b.file_pattern)));
        this.saving.set(false);
        this.dialogOpen.set(false);
        this.notify.success('File name pattern saved');
      },
      error: (error: unknown) => {
        this.saving.set(false);
        this.error.set(apiErrorMessage(error, 'Failed to save the pattern for the file name.'));
      },
    });
  }

  protected delete(deleted: ProjectFilePattern): void {
    this.confirm.confirm({
      title: 'Delete file name pattern',
      target: deleted.file_pattern,
      consequence: "Later SBOMs use the server's detection result for files with this name again: executable, archive, or neither. Already published SBOMs stay the same.",
      confirmLabel: 'Delete',
      failure: 'Failed to delete the pattern for the file name.',
      action: () => this.sbom.deleteFilePattern(this.project(), deleted.file_pattern),
    }).subscribe(() => {
      const index = this.filePatterns().indexOf(deleted);
      this.filePatterns.update((patterns) => patterns.filter((pattern) => pattern !== deleted));
      this.notify.success('File name pattern deleted');
      moveFocusAfterDelete(this.host.nativeElement, index, this.injector);
    });
  }
}
