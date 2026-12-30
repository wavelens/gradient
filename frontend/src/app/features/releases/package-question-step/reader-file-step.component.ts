/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, input, model, output } from '@angular/core';
import { FormsModule } from '@angular/forms';
import type { ProjectLockFileParser } from '@core/models';
import { ButtonComponent, CheckboxComponent, FormFieldComponent, InputDirective } from '@gradient/ui/ui';

@Component({
  selector: 'app-reader-file-step',
  imports: [ButtonComponent, CheckboxComponent, FormFieldComponent, FormsModule, InputDirective],
  template: `
    @if (isChanging()) {
      <p>Changes {{ reader()!.name }} for all files named {{ reader()!.file_pattern }}</p>
    } @else {
      <gr-form-field label="For files named" for="reader-file-pattern">
        <input grInput id="reader-file-pattern" autocomplete="off" [(ngModel)]="filePattern" />
      </gr-form-field>
      @if (reader(); as existing) {
        <div class="existing">
          <span>Already read by {{ existing.name }}</span>
          @if (canChange()) {
            <button grButton class="gr-button-padding-outside" type="button" text size="small" icon="edit" label="Change that reader" (click)="changeReader.emit(existing)"></button>
          }
        </div>
      }
      @if (reader() && !reader()!.pname) {
        <gr-checkbox [label]="'Only in ' + packageName()" [ngModel]="onlyInPackage()" (ngModelChange)="onlyInPackage.set($event)" />
      }
    }
  `,
  styleUrl: './reader-file-step.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ReaderFileStep {
  readonly filePattern = model.required<string>();
  readonly onlyInPackage = model.required<boolean>();
  readonly reader = input<ProjectLockFileParser>();
  readonly changedReader = input('');
  readonly packageName = input.required<string>();
  readonly isProgram = input(false, { transform: booleanAttribute });
  readonly changeReader = output<ProjectLockFileParser>();

  protected readonly isChanging = computed(() => !!this.reader() && this.reader()!.id === this.changedReader());
  protected readonly canChange = computed(() => {
    const reader = this.reader();
    return !!reader && !reader.managed && (this.isProgram() || !!reader.settings);
  });
}
