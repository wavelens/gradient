/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, input, model, output, signal, viewChild } from '@angular/core';
import { LowerCasePipe } from '@angular/common';
import { FormsModule } from '@angular/forms';
import { AutoCompleteComponent, type AutoCompleteSuggestion, ButtonComponent, SelectButtonComponent, TooltipDirective, loadErrorText } from '@gradient/ui/ui';
import { PermissionEntry } from '@core/models';
import { PermissionPickerComponent } from '../permission-picker/permission-picker.component';

export type TargetSelectionMode = 'all' | 'none' | 'specific';

export interface TargetPermissions {
  name: string;
  permissions: string[];
}

export interface PermissionsSelection {
  mode: TargetSelectionMode;
  all: string[];
  targets: TargetPermissions[];
}

export interface PermissionTargetOption {
  name: string;
  label: string;
  grantablePermissionIds: readonly string[] | null;
}

export function toPermissionsSelection(
  all: readonly string[],
  targets: readonly TargetPermissions[],
  lockedTargets: readonly string[] = [],
): PermissionsSelection {
  const rows = [
    ...lockedTargets.map((name) => ({ name, permissions: [...(targets.find((t) => t.name === name)?.permissions ?? [])] })),
    ...targets.filter((t) => !lockedTargets.includes(t.name)).map((t) => ({ name: t.name, permissions: [...t.permissions] })),
  ];
  const mode: TargetSelectionMode = rows.length ? 'specific' : all.length ? 'all' : 'none';
  return { mode, all: [...all], targets: rows };
}

const toRecord = (ids: readonly string[]): Record<string, boolean> => Object.fromEntries(ids.map((id) => [id, true]));
const fromRecord = (record: Record<string, boolean>): string[] => Object.keys(record).filter((id) => record[id]);

@Component({
  selector: 'app-api-key-target-permissions',
  standalone: true,
  imports: [FormsModule, LowerCasePipe, AutoCompleteComponent, ButtonComponent, SelectButtonComponent, TooltipDirective, PermissionPickerComponent],
  templateUrl: './api-key-target-permissions.component.html',
  styleUrl: './api-key-target-permissions.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ApiKeyTargetPermissionsComponent {
  label = input.required<string>();
  permissions = input.required<readonly PermissionEntry[]>();
  options = input<readonly PermissionTargetOption[]>([]);
  loadError = input<unknown>(null);
  retryLoadRequested = output<void>();
  allowAll = input(true, { transform: booleanAttribute });
  lockedTargets = input<readonly string[]>([]);
  checkedPermissionIds = input<readonly string[]>([]);
  selection = model.required<PermissionsSelection>();

  protected readonly loadErrorText = loadErrorText;
  private addField = viewChild(AutoCompleteComponent);
  private query = signal('');

  protected modeOptions = computed(() => [
    ...(this.allowAll() ? [{ label: 'All', value: 'all' }] : []),
    { label: 'None', value: 'none' },
    { label: 'Specific', value: 'specific' },
  ]);
  protected allSelection = computed(() => toRecord(this.selection().all));
  protected rows = computed(() =>
    this.selection().targets.map((target) => {
      const option = this.options().find((o) => o.name === target.name);
      return {
        name: target.name,
        label: option?.label ?? target.name,
        grantable: option?.grantablePermissionIds ?? null,
        locked: this.lockedTargets().includes(target.name),
        selection: toRecord(target.permissions),
      };
    }),
  );
  private addable = computed(() => {
    const taken = new Set(this.selection().targets.map((t) => t.name));
    return this.options().filter((o) => !taken.has(o.name));
  });
  protected canAdd = computed(() => this.addable().length > 0);
  protected suggestions = computed<AutoCompleteSuggestion[]>(() => {
    const query = this.query().trim().toLowerCase();
    return this.addable()
      .filter((o) => !query || o.label.toLowerCase().includes(query) || o.name.toLowerCase().includes(query))
      .map((o) => ({ label: o.label, value: o.name, textBelowLabel: o.label === o.name ? undefined : o.name }));
  });

  protected search(query: string): void {
    this.query.set(query);
  }

  protected setMode(mode: TargetSelectionMode): void {
    const current = this.selection();
    if (mode === current.mode) return;
    if (mode === 'all') this.selection.set({ mode, all: current.all.length ? current.all : [...this.checkedPermissionIds()], targets: [] });
    else if (mode === 'none') this.selection.set({ mode, all: [], targets: [] });
    else this.selection.set({ mode, all: [], targets: current.targets });
  }

  protected setAll(record: Record<string, boolean>): void {
    this.selection.update((current) => ({ ...current, all: fromRecord(record) }));
  }

  protected clearAll(): void {
    this.selection.update((current) => ({ ...current, all: [] }));
  }

  protected setTarget(name: string, record: Record<string, boolean>): void {
    this.selection.update((current) => ({
      ...current,
      targets: current.targets.map((t) => (t.name === name ? { name, permissions: fromRecord(record) } : t)),
    }));
  }

  protected add(name: string): void {
    const option = this.addable().find((o) => o.name === name);
    this.addField()?.writeValue('');
    this.query.set('');
    if (!option) return;
    const grantable = option.grantablePermissionIds;
    const permissions = this.checkedPermissionIds().filter((id) => grantable?.includes(id) ?? true);
    this.selection.update((current) => ({ ...current, mode: 'specific', targets: [...current.targets, { name, permissions }] }));
  }

  protected remove(name: string): void {
    this.selection.update((current) => ({ ...current, targets: current.targets.filter((t) => t.name !== name) }));
  }
}
