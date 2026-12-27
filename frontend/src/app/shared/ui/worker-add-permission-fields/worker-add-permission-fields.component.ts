/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, input, model } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Observable } from 'rxjs';
import { getMaxValueError, NEW_REGISTRATION_DEFAULTS, WorkerRegistrationSettings } from '@core/models';
import { CheckboxComponent, FormFieldComponent, InputDirective } from '@gradient/ui/ui';
import { ConfirmService } from '@shared/confirm';

export function confirmDisableAddWorkersAndSave<T>(
  confirm: ConfirmService,
  proxy: string,
  addedWorkerCount: number,
  save: () => Observable<T>,
): Observable<T> {
  return confirm.confirm({
    title: 'Disconnect Added Workers',
    target: proxy,
    consequence: `All workers of this proxy (${addedWorkerCount}) disconnect at once, and their jobs return to the queue. The proxy can't add workers until you allow it again.`,
    confirmLabel: 'Save and Disconnect',
    failure: 'Failed to save the worker.',
    action: save,
  });
}

@Component({
  selector: 'app-worker-add-permission-fields',
  standalone: true,
  imports: [CheckboxComponent, FormFieldComponent, FormsModule, InputDirective],
  template: `
    <gr-form-field>
      <gr-checkbox
        [inputId]="idPrefix() + '-can-manage-workers'"
        label="Can add workers"
        [binary]="true"
        [ngModel]="value().can_manage_workers"
        (ngModelChange)="allow($event)"
      />
    </gr-form-field>
    @if (value().can_manage_workers) {
      <gr-form-field label="Maximum added workers" [for]="idPrefix() + '-max-added-workers'"
        [invalid]="!!maxError()" [error]="maxError() ?? ''">
        <input grInput type="number" min="0" max="1000" [id]="idPrefix() + '-max-added-workers'"
          [ngModel]="value().max_added_workers" (ngModelChange)="limit($event)" />
      </gr-form-field>
    }
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class WorkerAddPermissionFieldsComponent {
  value = model.required<WorkerRegistrationSettings>();
  idPrefix = input.required<string>();

  protected maxError(): string | null {
    return getMaxValueError(this.value());
  }

  protected allow(allowed: boolean): void {
    const max = getMaxValueError(this.value()) ? NEW_REGISTRATION_DEFAULTS.max_added_workers : this.value().max_added_workers;
    this.value.set({ can_manage_workers: allowed, max_added_workers: max });
  }

  protected limit(max: number): void {
    this.value.update((value) => ({ ...value, max_added_workers: max }));
  }
}
