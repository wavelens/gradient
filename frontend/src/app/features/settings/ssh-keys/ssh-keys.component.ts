/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, inject } from '@angular/core';
import { UserService } from '@core/services/user.service';
import { ConfigService } from '@core/services/config.service';
import { ButtonComponent, CopyFieldComponent, FormFieldComponent, PageLayoutComponent } from '@gradient/ui/ui';
import { SshKeyListComponent } from '@shared/ssh-keys/ssh-key-list.component';
import { SettingsNavComponent } from '../settings-nav/settings-nav.component';

@Component({
  selector: 'app-ssh-keys',
  standalone: true,
  imports: [SettingsNavComponent, ButtonComponent, CopyFieldComponent, FormFieldComponent, PageLayoutComponent, SshKeyListComponent],
  templateUrl: './ssh-keys.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class SshKeysComponent {
  private config = inject(ConfigService);
  protected requests = inject(UserService).sshKeys;

  readonly storeUrl = `ssh-ng://<project>@${location.hostname}`;
  readonly buildHostCommand = `nixos-rebuild switch --build-host ${this.storeUrl}`;
  readonly sshConfig = `Host ${location.hostname}\n  Port ${this.config.sshPort ?? 2222}\n  User <project>`;
}
