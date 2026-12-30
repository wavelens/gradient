/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, ElementRef, input, model, viewChild } from '@angular/core';
import { ButtonComponent } from '@gradient/ui/ui';
import { formatBytes } from '@shared/text';

@Component({
  selector: 'app-file-chooser',
  imports: [ButtonComponent],
  template: `
    <input #chooser type="file" hidden [accept]="accept()" [attr.aria-label]="label()" (change)="choose(chooser)" />
    <button #button grButton type="button" severity="secondary" icon="upload_file" [label]="file() ? 'Choose another file' : label()" (click)="chooser.click()"></button>
    @if (file(); as chosen) {
      <span role="status">{{ chosen.name }}, {{ formatBytes(chosen.size) }}</span>
    }
  `,
  styleUrl: './file-chooser.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class FileChooserComponent {
  readonly file = model<File | null>(null);
  readonly label = input('Choose file');
  readonly accept = input('');

  protected readonly formatBytes = formatBytes;
  private readonly button = viewChild.required('button', { read: ElementRef<HTMLElement> });

  focus(): void {
    this.button().nativeElement.focus();
  }

  protected choose(chooser: HTMLInputElement): void {
    const chosen = chooser.files?.[0];
    if (chosen) this.file.set(chosen);
    chooser.value = '';
  }
}
