/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, inject, input, output, signal } from '@angular/core';
import { ButtonComponent } from '@gradient/ui/ui';
import { GitHostConnectionResponse, GitHostConnectionSummary } from '@core/models';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { NotifyService } from '@core/services/notify.service';

@Component({
  selector: 'app-add-repository-host-button',
  standalone: true,
  imports: [ButtonComponent],
  template: `
    <button grButton icon="add" [size]="size()" [severity]="primary() ? 'primary' : 'secondary'"
      [label]="'Allow ' + host() + ' on ' + (connection().display_name || connection().name)"
      [loading]="saving()" [disabled]="saving()" (click)="add()" data-testid="add-repository-host"></button>
  `,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class AddRepositoryHostButtonComponent {
  private connections = inject(GitHostConnectionsApi);
  private notify = inject(NotifyService);
  connection = input.required<GitHostConnectionSummary>();
  host = input.required<string>();
  primary = input(false);
  size = input<'small' | 'normal'>('normal');
  added = output<GitHostConnectionResponse>();
  saving = signal(false);

  add(): void {
    const connection = this.connection();
    this.saving.set(true);
    this.connections
      .patch(connection.owner, connection.id, { allowed_repository_hosts: [...(connection.allowed_repository_hosts ?? []), this.host()] })
      .subscribe({
        next: (updated) => {
          this.saving.set(false);
          this.added.emit(updated);
        },
        error: (error: unknown) => {
          this.saving.set(false);
          this.notify.failure(`Failed to allow ${this.host()} on ${connection.display_name || connection.name}`, error);
        },
      });
  }
}
