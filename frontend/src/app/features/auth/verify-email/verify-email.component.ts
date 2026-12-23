/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, inject, signal } from '@angular/core';
import { ActivatedRoute, RouterLink } from '@angular/router';
import { ButtonComponent, LoadingSpinnerComponent, LogoComponent, MessageBannerComponent } from '@gradient/ui/ui';
import { apiErrorMessage } from '@core/services/api.service';
import { AuthService } from '@core/services/auth.service';
import { ConfigService } from '@core/services/config.service';
import { links } from '@shared/routing';

@Component({
  selector: 'app-verify-email',
  standalone: true,
  imports: [RouterLink, ButtonComponent, LoadingSpinnerComponent, LogoComponent, MessageBannerComponent],
  templateUrl: './verify-email.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: '../login/login.component.scss',
})
export class VerifyEmailComponent implements OnInit {
  protected readonly links = links;
  protected readonly logoUrl = inject(ConfigService).logoUrl;
  private authService = inject(AuthService);
  private route = inject(ActivatedRoute);

  verified = signal(false);
  errorMessage = signal<string | null>(null);

  ngOnInit(): void {
    this.authService.verifyEmail(this.route.snapshot.queryParamMap.get('token') ?? '').subscribe({
      next: () => this.verified.set(true),
      error: (error: unknown) => this.errorMessage.set(apiErrorMessage(error, "Couldn't verify the email address.")),
    });
  }
}
