/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, input, output } from '@angular/core';
import { ButtonComponent, EntryRowComponent } from '@gradient/ui/ui';
import { ServerConfigurationManagedLockButtonComponent } from '@shared/access';

@Component({
  selector: 'app-project-sbom-row',
  imports: [ButtonComponent, EntryRowComponent, ServerConfigurationManagedLockButtonComponent],
  template: `
    <gr-entry-row>
      <span [class.mono]="isNameMonospace()">{{ name() }}</span>
      @if (managed()) {
        &nbsp;<app-server-configuration-managed-lock-button />
      }
      <span slot="description" [class.mono]="isTechnicalDescription()">{{ description() }}</span>
      <div slot="menu" class="phone-icon-buttons">
        @if (readOnly()) {
          <button grButton label="View" icon="visibility" severity="secondary" size="small" [attr.aria-label]="'View ' + name()" (click)="editOrViewRequested.emit()"></button>
        } @else if (canEdit() && !managed()) {
          <button grButton label="Edit" icon="edit" severity="secondary" size="small" [attr.aria-label]="'Edit ' + name()" (click)="editOrViewRequested.emit()"></button>
          <button grButton label="Delete" icon="delete" severity="danger" size="small" [attr.aria-label]="'Delete ' + name()" (click)="deletePressed.emit()"></button>
        }
      </div>
    </gr-entry-row>
  `,
  styles: `
    :host { display: contents; }
    .phone-icon-buttons { display: flex; gap: 8px; margin-inline-end: 8px; }
    :host(:not(:first-child)) gr-entry-row { border-top: 1px solid var(--gr-border-subtle); }
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ProjectSbomRowComponent {
  readonly name = input.required<string>();
  readonly description = input.required<string>();
  readonly isNameMonospace = input(false, { transform: booleanAttribute });
  readonly isTechnicalDescription = input(false, { transform: booleanAttribute });
  readonly managed = input(false, { transform: booleanAttribute });
  readonly canEdit = input(false, { transform: booleanAttribute });
  readonly readOnly = input(false, { transform: booleanAttribute });
  readonly editOrViewRequested = output<void>();
  readonly deletePressed = output<void>();
}
