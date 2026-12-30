/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { DestroyRef, Injectable, inject } from '@angular/core';
import { Observable, defaultIfEmpty, of } from 'rxjs';
import { ConfirmService } from '@shared/confirm';

export interface UnsavedChanges {
  mark(): void;
  changed(): boolean;
  hasUnsavedInput(): boolean;
  canLeave(): boolean | Observable<boolean>;
}

@Injectable({ providedIn: 'root' })
export class SettingsFormGuard {
  private forms = new Set<UnsavedChanges>();

  add(form: UnsavedChanges, destroyRef: DestroyRef): void {
    this.forms.add(form);
    destroyRef.onDestroy(() => this.forms.delete(form));
  }

  confirmUnsavedChanges(): Observable<boolean> {
    const answer = [...this.forms].find((form) => form.hasUnsavedInput())?.canLeave() ?? true;
    return typeof answer === 'boolean' ? of(answer) : answer;
  }
}

/// Use this helper to track the settings form against the last saved state. Call `mark()` after load and after each save. Create the helper in an injection context. The helper can warn before the browser tab closes and before in-app navigation through `canLeave()`.
export function unsavedChanges(read: () => unknown, page: string, hasUnsavedDialogInput: () => boolean = () => false): UnsavedChanges {
  const confirm = inject(ConfirmService);
  let saved: string | null = null;
  const snapshot = () => JSON.stringify(read());
  const changed = () => saved !== null && snapshot() !== saved;
  const hasUnsavedInput = () => changed() || hasUnsavedDialogInput();

  const beforeUnload = (event: BeforeUnloadEvent) => {
    if (hasUnsavedInput()) event.preventDefault();
  };
  window.addEventListener('beforeunload', beforeUnload);
  const destroyRef = inject(DestroyRef);
  destroyRef.onDestroy(() => window.removeEventListener('beforeunload', beforeUnload));

  const form: UnsavedChanges = {
    mark: () => (saved = snapshot()),
    changed,
    hasUnsavedInput,
    canLeave: () =>
      !hasUnsavedInput() ||
      confirm
        .confirm({
          title: 'Leave Without Saving',
          target: page,
          consequence: 'All edits disappear.',
          confirmLabel: 'Leave',
          severity: 'danger',
          action: () => of(true),
        })
        .pipe(defaultIfEmpty(false)),
  };
  inject(SettingsFormGuard).add(form, destroyRef);
  return form;
}

export function mergeServerFieldsKeepingEdits<Form extends object>(formAtRequest: Form, currentForm: Form, serverForm: Form): Form {
  const isEdited = (key: string) => JSON.stringify(currentForm[key as keyof Form]) !== JSON.stringify(formAtRequest[key as keyof Form]);
  return { ...serverForm, ...Object.fromEntries(Object.entries(currentForm).filter(([key]) => isEdited(key))) };
}

export interface UnsavedChangesFlag {
  mark(): void;
  changed(): boolean;
}

export function dialogFormChangesSinceOpen(read: () => unknown): UnsavedChangesFlag {
  let opened: string | null = null;
  return {
    mark: () => (opened = JSON.stringify(read())),
    changed: () => opened !== null && JSON.stringify(read()) !== opened,
  };
}
