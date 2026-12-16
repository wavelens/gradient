/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, input, model, signal } from '@angular/core';
import { InputDirective } from '@gradient/ui/ui';
import { permissionLabelWithCapitalizedFirstLetter } from '@shared/text';
import { getLowestBuiltInRoleForPermissionWireName } from '@shared/access';
import { PermissionEntry } from '@core/models';
import { CheckGroupsComponent, type CheckGroup } from '../check-groups/check-groups.component';

const viewPermissionIds = new Set(['viewProject', 'viewCache']);

@Component({
  selector: 'app-permission-picker',
  standalone: true,
  imports: [CheckGroupsComponent, InputDirective],
  template: `
    <input
      grInput
      type="search"
      class="permission-search"
      placeholder="Search Permissions"
      aria-label="Search permissions"
      [value]="query()"
      (input)="query.set($any($event.target).value)"
    />
    @if (visibleGroups().length) {
      <app-check-groups [groups]="visibleGroups()" [selected]="selected()" (selectedChange)="select($event)" />
    } @else {
      <p class="permission-search-empty">No Matching Permissions</p>
    }
  `,
  styles: `
    @use '@gradient/ui/styles/variables' as *;
    :host { display: flex; flex-direction: column; gap: $spacing-sm; }
    .permission-search-empty { margin: 0; color: var(--gr-text-muted); }
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class PermissionPickerComponent {
  permissions = input.required<readonly PermissionEntry[]>();
  serverWidePermissions = input<readonly PermissionEntry[]>([]);
  selection = model<Record<string, boolean>>({});
  selectablePermissionIds = input<readonly string[] | null>(null);
  viewPermissionIsRequired = input(false, { transform: booleanAttribute });
  protected query = signal('');

  private allPermissions = computed(() => [...this.permissions(), ...this.serverWidePermissions()]);

  private selectable(id: string): boolean {
    return this.selectablePermissionIds()?.includes(id) ?? true;
  }

  private locked(id: string): boolean {
    return this.viewPermissionIsRequired() && viewPermissionIds.has(id);
  }

  private groups = computed<CheckGroup[]>(() => {
    const item = (p: PermissionEntry) => ({
      value: p.id,
      label: permissionLabelWithCapitalizedFirstLetter(p.id),
      description: p.permission_explanation,
      disabled: !this.selectable(p.id) || this.locked(p.id),
    });
    const group = (label: string, role: 'View' | 'Write' | 'Admin'): CheckGroup => ({
      label,
      items: this.permissions().filter((p) => getLowestBuiltInRoleForPermissionWireName(p.id) === role).map(item),
    });
    return [
      group('Read', 'View'),
      group('Write', 'Write'),
      group('Admin', 'Admin'),
      { label: 'Whole Server', items: this.serverWidePermissions().map(item) },
    ].filter((g) => g.items.length > 0);
  });
  protected visibleGroups = computed<CheckGroup[]>(() => {
    const query = this.query().trim().toLowerCase();
    if (!query) return this.groups();
    const matches = (...texts: (string | undefined)[]) => texts.some((text) => text?.toLowerCase().includes(query));
    return this.groups()
      .map((g) => (matches(g.label) ? g : { ...g, items: g.items.filter((i) => matches(i.label, i.description)) }))
      .filter((g) => g.items.length > 0);
  });
  protected selected = computed(() =>
    this.allPermissions()
      .map((p) => p.id)
      .filter((id) => this.locked(id) || (this.selection()[id] && this.selectable(id))),
  );

  protected select(ids: string[]): void {
    this.selection.set(Object.fromEntries(this.allPermissions().map((p) => [p.id, ids.includes(p.id) || this.locked(p.id)])));
  }
}
