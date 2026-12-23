/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute, RouterLink } from '@angular/router';
import {
  ButtonComponent,
  FormFieldComponent,
  InputDirective,
  LogoComponent,
  MessageBannerComponent,
  PasswordInputComponent,
} from '@gradient/ui/ui';
import { apiErrorMessage } from '@core/services/api.service';
import { AuthService } from '@core/services/auth.service';
import { ConfigService } from '@core/services/config.service';
import { links } from '@shared/routing';

@Component({
  selector: 'app-reset-password',
  standalone: true,
  imports: [FormsModule, RouterLink, ButtonComponent, FormFieldComponent, InputDirective, LogoComponent, MessageBannerComponent, PasswordInputComponent],
  templateUrl: './reset-password.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: '../login/login.component.scss',
})
export class ResetPasswordComponent {
  protected readonly links = links;
  protected readonly logoUrl = inject(ConfigService).logoUrl;
  protected readonly token = inject(ActivatedRoute).snapshot.queryParamMap.get('token');
  private authService = inject(AuthService);

  loginname = '';
  newPassword = '';
  loading = signal(false);
  done = signal(false);
  errorMessage = signal<string | null>(null);

  submit(): void {
    if (this.loading()) return;
    this.loading.set(true);
    this.errorMessage.set(null);
    const request = this.token
      ? this.authService.resetPassword({ token: this.token, new_password: this.newPassword })
      : this.authService.requestPasswordReset({ loginname: this.loginname.trim() });
    request.subscribe({
      next: () => {
        this.loading.set(false);
        this.done.set(true);
      },
      error: (error: unknown) => {
        this.loading.set(false);
        this.errorMessage.set(apiErrorMessage(error, "Couldn't reset the password."));
      },
    });
  }
}
