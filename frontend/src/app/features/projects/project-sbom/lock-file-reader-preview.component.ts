/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, effect, inject, input, signal } from '@angular/core';
import type { LockFilePreview } from '@core/models';
import { apiErrorMessage } from '@core/services/api.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { ButtonComponent, FormFieldComponent, LoadStateComponent, TableComponent } from '@gradient/ui/ui';
import { FileChooserComponent } from '@shared/forms';
import { lockFileSummaryLine } from '@shared/lock-file-column-meaning-chooser/lock-file-table';
import { LabelHelpComponent } from '@shared/ui';

const templateUrl = 'https://github.com/wavelens/gradient/tree/main/docs/examples/lock-file-reader';

@Component({
  selector: 'app-lock-file-reader-preview',
  imports: [ButtonComponent, FileChooserComponent, FormFieldComponent, LabelHelpComponent, LoadStateComponent, TableComponent],
  templateUrl: './lock-file-reader-preview.component.html',
  styleUrl: './lock-file-reader-preview.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class LockFileReaderPreview {
  private readonly api = inject(SbomApiService);

  readonly project = input.required<string>();
  readonly program = input.required<File | null>();

  protected readonly templateUrl = templateUrl;
  protected readonly lockFileSummaryLine = lockFileSummaryLine;
  protected readonly sample = signal<File | null>(null);
  protected readonly preview = signal<LockFilePreview | null>(null);
  protected readonly failed = signal<string | null>(null);
  protected readonly attempt = signal(0);

  constructor() {
    effect((onCleanup) => {
      this.attempt();
      const [program, sample] = [this.program(), this.sample()];
      this.preview.set(null);
      this.failed.set(null);
      if (!program || !sample) return;
      const run = this.api.previewSampleLockFile(this.project(), sample, undefined, program).subscribe({
        next: (preview) => this.preview.set(preview),
        error: (error: unknown) => this.failed.set(apiErrorMessage(error, 'The server did not answer. Try again.')),
      });
      onCleanup(() => run.unsubscribe());
    });
  }

  protected runAgain(): void {
    this.attempt.update((attempt) => attempt + 1);
  }
}
