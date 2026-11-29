/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, ElementRef, inject, signal, ChangeDetectionStrategy } from '@angular/core';
import { CommonModule } from '@angular/common';
import { FormBuilder, FormGroup, ReactiveFormsModule, Validators } from '@angular/forms';
import { ActivatedRoute, Router, RouterModule } from '@angular/router';
import { AuthService } from '@core/services/auth.service';
import { ApiError } from '@core/services/api.service';
import { ConfigService } from '@core/services/config.service';
import { take } from 'rxjs';
import { environment } from '@environments/environment';
import {
  ButtonComponent,
  CheckboxComponent,
  FormFieldComponent,
  InputDirective,
  LogoComponent,
  MessageBannerComponent,
  PasswordInputComponent,
} from '@gradient/ui/ui';
import { getSafeSignInReturnTargetOrNull, goToSignInReturnTarget, links } from '@shared/routing';
import { injectRevealFirstInvalid } from '@shared/forms';
import { plural } from '@shared/text';
import { TermsAcceptanceNoticeComponent } from '../terms-acceptance-notice/terms-acceptance-notice.component';

const LOGIN_ERRORS: Record<string, string> = {
  deactivated: 'This account is deactivated.',
  account_exists: 'An account already exists with this username or email.',
  username_taken: 'The username is taken. Sign in and connect the account from your profile instead.',
  no_verified_email: 'The account has no verified primary email.',
  unusable_username: 'The username of the account cannot be used here.',
  external_account_too_recent: 'The account from the sign-in provider is too new for sign-in here. Retry later.',
  session_cookie_missing: "Sign-in succeeded, but the browser didn't save the session cookie. Allow cookies for this site, then sign in again.",
  failed: 'Sign-in failed. Please try again.',
};

function getSignInErrorBannerText(error: unknown): string {
  if (error instanceof ApiError && error.status === 429) {
    return error.retryAfterSeconds
      ? `Too many sign-in attempts. Try again in ${plural(error.retryAfterSeconds, 'second')}.`
      : 'Too many sign-in attempts. Try again later.';
  }
  return (error instanceof Error && error.message) || 'Login failed. Please try again.';
}

@Component({
  selector: 'app-login',
  standalone: true,
  imports: [CommonModule, ReactiveFormsModule, RouterModule, ButtonComponent, FormFieldComponent, InputDirective, MessageBannerComponent, PasswordInputComponent, CheckboxComponent, LogoComponent, TermsAcceptanceNoticeComponent],
  templateUrl: './login.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './login.component.scss',
})
export class LoginComponent {
  protected readonly links = links;
  private fb = inject(FormBuilder);
  private authService = inject(AuthService);
  private router = inject(Router);
  private route = inject(ActivatedRoute);
  private config = inject(ConfigService);
  private host = inject<ElementRef<HTMLElement>>(ElementRef);
  private revealFirstInvalid = injectRevealFirstInvalid();

  loginForm: FormGroup;
  errorMessage = signal<string | null>(null);
  readonly signInReason = this.route.snapshot.queryParamMap.get('reason');
  readonly usernameFromRegistration = this.route.snapshot.queryParamMap.get('registered');
  protected readonly returnTargetAfterSignIn = getSafeSignInReturnTargetOrNull(this.route.snapshot.queryParamMap.get('next'), this.config.allowedLoginNextHosts);
  loading = signal(false);
  showPassword = signal(false);
  get oidcEnabled() { return this.config.oidcEnabled; }
  get logoUrl() { return this.config.logoUrl; }
  get loginProviders() { return this.config.loginProviders; }
  get passwordLoginEnabled() { return this.config.passwordLoginEnabled; }
  get registrationDisabled() { return this.config.registrationDisabled; }

  constructor() {
    this.loginForm = this.fb.group({
      username: [this.usernameFromRegistration ?? '', [Validators.required]],
      password: ['', [Validators.required]],
      rememberMe: [false],
    });

    const loginError = this.route.snapshot.queryParamMap.get('login_error');
    if (loginError) {
      this.errorMessage.set(LOGIN_ERRORS[loginError] ?? LOGIN_ERRORS['failed']);
    }

    this.authService.initialized$.pipe(take(1)).subscribe(() => {
      if (this.authService.isAuthenticated()) {
        this.navigateAfterLogin();
      }
    });
  }

  private navigateAfterLogin(): void {
    const target = this.returnTargetAfterSignIn;
    if (target) goToSignInReturnTarget(this.router, target);
    else void this.router.navigateByUrl(links.dashboard());
  }

  onSubmit(): void {
    if (this.loading()) return;
    if (this.loginForm.invalid) {
      this.loginForm.markAllAsTouched();
      this.revealFirstInvalid(() => this.host.nativeElement);
      return;
    }
    this.loading.set(true);
    this.errorMessage.set(null);

    const { username, password, rememberMe } = this.loginForm.value;

    this.authService.login(username, password, rememberMe).subscribe({
      next: () => {
        this.loading.set(false);
        this.navigateAfterLogin();
      },
      error: (error) => {
        this.loading.set(false);
        this.errorMessage.set(getSignInErrorBannerText(error));
        const password = this.host.nativeElement.querySelector<HTMLInputElement>('#password');
        password?.focus();
        password?.select();
      },
    });
  }

  loginWithOIDC(): void {
    this.redirectTo('auth/oidc/login');
  }

  loginWithProvider(id: string): void {
    this.redirectTo(`auth/providers/${encodeURIComponent(id)}/login`);
  }

  private redirectTo(path: string): void {
    if (this.returnTargetAfterSignIn) sessionStorage.setItem('oidc_next', this.returnTargetAfterSignIn);
    window.location.href = `${environment.apiUrl}/${path}`;
  }
}
