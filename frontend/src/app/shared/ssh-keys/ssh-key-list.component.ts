/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, inject, input, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { apiErrorMessage } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import { SshKeyListRow, SshKeyRequests } from '@core/services/ssh-key-requests';
import { PermissionEntry } from '@core/models';
import { ConfirmService } from '@shared/confirm';
import { ServerTimestampToLocalDateTimePipe, summarizePermissions } from '@shared/text';
import { PermissionPickerComponent } from '@shared/ui';
import {
  ButtonComponent,
  DialogComponent,
  FormFieldComponent,
  InputDirective,
  LoadStateComponent,
  RowComponent,
  RowListComponent,
} from '@gradient/ui/ui';

const OPENSSH_PUBLIC_KEY =
  /^(?:ssh-(?:ed25519|rsa|dss)|ecdsa-sha2-nistp(?:256|384|521)|sk-(?:ssh-ed25519|ecdsa-sha2-nistp256)@openssh\.com)\s+[A-Za-z0-9+/]+={0,3}(?:\s.*)?$/;

function sshKeyComment(publicKey: string): string {
  return publicKey.trim().split(/\s+/).slice(2).join(' ');
}

@Component({
  selector: 'app-ssh-key-list',
  standalone: true,
  imports: [
    ServerTimestampToLocalDateTimePipe,
    FormsModule,
    ButtonComponent,
    DialogComponent,
    FormFieldComponent,
    InputDirective,
    LoadStateComponent,
    PermissionPickerComponent,
    RowComponent,
    RowListComponent,
  ],
  templateUrl: './ssh-key-list.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class SshKeyListComponent implements OnInit {
  requests = input.required<SshKeyRequests>();
  permissions = input<readonly PermissionEntry[] | null>(null);
  selectablePermissionIds = input<readonly string[] | null>(null);

  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);

  protected readonly summarizePermissions = summarizePermissions;
  loading = signal(true);
  loadError = signal<unknown>(null);
  saving = signal(false);
  errorMessage = signal<string | null>(null);
  keys = signal<SshKeyListRow[]>([]);
  showDialog = signal(false);
  attempted = signal(false);
  formName = '';
  formPublicKey = '';
  formPermissions: Record<string, boolean> = {};
  private nameFromKey = '';

  ngOnInit(): void {
    this.loadKeys();
  }

  loadKeys(): void {
    this.loading.set(true);
    this.loadError.set(null);
    this.requests()
      .list()
      .subscribe({
        next: (keys) => {
          this.keys.set(keys);
          this.loading.set(false);
        },
        error: (error: unknown) => {
          this.loadError.set(error);
          this.loading.set(false);
        },
      });
  }

  openDialog(): void {
    this.formName = '';
    this.formPublicKey = '';
    this.formPermissions = { viewProject: true };
    this.nameFromKey = '';
    this.errorMessage.set(null);
    this.attempted.set(false);
    this.showDialog.set(true);
  }

  nameError(): string | null {
    return this.attempted() && !this.formName.trim() ? 'Enter a name.' : null;
  }

  publicKeyError(): string | null {
    const key = this.formPublicKey.trim();
    if (!key) return this.attempted() ? 'Paste a public key.' : null;
    return OPENSSH_PUBLIC_KEY.test(key) ? null : 'Paste an OpenSSH public key, for example the contents of ~/.ssh/id_ed25519.pub.';
  }

  private selectedPermissions(): string[] {
    const selectable = this.selectablePermissionIds();
    return (this.permissions() ?? [])
      .map((permission) => permission.id)
      .filter((id) => this.formPermissions[id] && (selectable?.includes(id) ?? true));
  }

  permissionsError(): string | null {
    return this.attempted() && this.permissions() && !this.selectedPermissions().length ? 'Select at least one permission.' : null;
  }

  onPublicKeyChange(publicKey: string): void {
    this.formPublicKey = publicKey;
    const comment = sshKeyComment(publicKey);
    const nameUntouched = this.formName === '' || this.formName === this.nameFromKey;
    if (comment && nameUntouched) {
      this.formName = comment;
      this.nameFromKey = comment;
    }
  }

  addKey(): void {
    if (this.saving()) return;
    this.attempted.set(true);
    if (this.nameError() || this.publicKeyError() || this.permissionsError()) return;
    this.saving.set(true);
    this.errorMessage.set(null);
    const body = { name: this.formName.trim(), public_key: this.formPublicKey.trim() };
    this.requests()
      .add(this.permissions() ? { ...body, permissions: this.selectedPermissions() } : body)
      .subscribe({
        next: () => {
          this.saving.set(false);
          this.showDialog.set(false);
          this.notify.success('Added SSH key');
          this.loadKeys();
        },
        error: (err: unknown) => {
          this.saving.set(false);
          this.errorMessage.set(apiErrorMessage(err, 'Could not add the key.'));
        },
      });
  }

  deleteKey(key: SshKeyListRow): void {
    this.confirm
      .confirm({
        title: 'Delete SSH key',
        target: key.name,
        consequence: 'Connections that use this key are refused.',
        confirmLabel: 'Delete',
        failure: 'Failed to delete the SSH key.',
        action: () => this.requests().delete(key.id),
      })
      .subscribe(() => {
        this.notify.success('Deleted SSH key');
        this.loadKeys();
      });
  }
}
