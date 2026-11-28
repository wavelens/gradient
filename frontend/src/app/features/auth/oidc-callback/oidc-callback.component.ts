/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, OnInit, inject, ChangeDetectionStrategy } from '@angular/core';
import { Router } from '@angular/router';
import { AuthService } from '@core/services/auth.service';
import { ApiError } from '@core/services/api.service';
import { ConfigService } from '@core/services/config.service';
import { getSafeSignInReturnTargetOrNull, goToSignInReturnTarget, links } from '@shared/routing';

@Component({
  selector: 'app-oidc-callback',
  standalone: true,
  changeDetection: ChangeDetectionStrategy.Eager,
  template: '<p>Completing sign-in...</p>',
})
export class OidcCallbackComponent implements OnInit {
  private router = inject(Router);
  private authService = inject(AuthService);
  private config = inject(ConfigService);

  ngOnInit(): void {
    const next = getSafeSignInReturnTargetOrNull(sessionStorage.getItem('oidc_next'), this.config.allowedLoginNextHosts);
    sessionStorage.removeItem('oidc_next');
    this.authService.loginWithCookie().subscribe({
      next: () => (next ? goToSignInReturnTarget(this.router, next) : void this.router.navigateByUrl(links.dashboard())),
      error: (error: unknown) => {
        const code = error instanceof ApiError && error.status === 401 ? 'session_cookie_missing' : 'failed';
        void this.router.navigateByUrl(links.loginPageAfterSingleSignOnError(code));
      },
    });
  }
}
