/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, ElementRef, OnInit, computed, inject, signal, ChangeDetectionStrategy } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { Subject, of, switchMap } from 'rxjs';
import { CommonModule, DOCUMENT } from '@angular/common';
import { ActivatedRoute, Router, RouterModule } from '@angular/router';
import { FormsModule } from '@angular/forms';
import { UserService } from '@core/services/user.service';
import { AuthService } from '@core/services/auth.service';
import { ThemeService, ThemePreference } from '@core/services/theme.service';
import { ApiError, apiErrorMessage } from '@core/services/api.service';
import { apiErrorCodeToFormFieldName, checkUsernameAvailability } from '@core/services/account-form-api-checks';
import { NotifyService } from '@core/services/notify.service';
import { environment } from '@environments/environment';
import {
  ButtonComponent,
  DialogComponent,
  FieldRowComponent,
  FormFieldComponent,
  InputDirective,
  LoadStateComponent,
  MessageBannerComponent,
  PageLayoutComponent,
  RowComponent,
  RowListComponent,
  SelectButtonComponent,
  SettingsSectionComponent,
  SubmitDirective,
} from '@gradient/ui/ui';
import { injectRevealFirstInvalid, unsavedChanges } from '@shared/forms';
import { CanComponentDeactivate } from '@core/guards/unsaved-changes.guard';
import { ConnectedLoginProvider, PatchUserSettingsRequest } from '@core/models';
import { SettingsNavComponent } from '../settings-nav/settings-nav.component';
import { USERNAME_PATTERN, USERNAME_RULE } from '@features/auth/username-rule';

interface ProfileForm {
  username: string;
  name: string;
  email: string;
}

const EMAIL = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

const FIELD_CHECKS: Record<keyof ProfileForm, (value: string) => string | null> = {
  username: (value) => {
    if (!value) return 'Enter a username.';
    return USERNAME_PATTERN.test(value) ? null : USERNAME_RULE;
  },
  name: (value) => (value ? null : 'Enter a full name.'),
  email: (value) => {
    if (!value) return 'Enter an email address.';
    return EMAIL.test(value) ? null : 'Enter an email address such as name@example.com.';
  },
};

const FIELDS = Object.keys(FIELD_CHECKS) as (keyof ProfileForm)[];

const CONNECT_ERRORS: Record<string, string> = {
  taken: 'This account is already connected to another user.',
  already_connected: 'An account of this provider is already connected.',
  signed_out: 'You signed out before the provider answered. Sign in again and retry.',
  failed: 'Connecting the account failed. Please try again.',
};

@Component({
  selector: 'app-profile',
  standalone: true,
  imports: [
    SettingsNavComponent,
    CommonModule,
    RouterModule,
    FormsModule,
    DialogComponent,
    ButtonComponent,
    InputDirective,
    LoadStateComponent,
    PageLayoutComponent,
    FieldRowComponent,
    FormFieldComponent,
    SettingsSectionComponent,
    MessageBannerComponent,
    RowComponent,
    RowListComponent,
    SelectButtonComponent,
    SubmitDirective,
  ],
  templateUrl: './profile.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ProfileComponent implements OnInit, CanComponentDeactivate {
  private userService = inject(UserService);
  private authService = inject(AuthService);
  private router = inject(Router);
  private route = inject(ActivatedRoute);
  private notify = inject(NotifyService);
  private host = inject(ElementRef<HTMLElement>);
  private document = inject(DOCUMENT);
  private revealFirstInvalid = injectRevealFirstInvalid();
  theme = inject(ThemeService);

  loading = signal(true);
  loadError = signal<unknown>(null);
  saving = signal(false);
  deleting = signal(false);
  isOidc = signal(false);
  isManaged = signal(false);
  hasPassword = signal(true);
  loginProviders = signal<ConnectedLoginProvider[]>([]);
  disconnecting = signal<string | null>(null);

  isProfileReadOnly = computed(() => this.isManaged() || this.isOidc());

  showDeleteDialog = signal(false);
  savedUsername = signal('');
  pendingEmail = signal<string | null>(null);
  changingPassword = signal(false);
  errorMessage = signal<string | null>(null);
  successMessage = signal<string | null>(null);
  deleteError = signal<string | null>(null);
  deletePassword = '';
  deleteUsernameConfirm = '';
  confirmEmailPassword = '';
  currentPassword = '';
  newPassword = '';

  formData: ProfileForm = { username: '', name: '', email: '' };
  private saved: ProfileForm = { ...this.formData };
  readonly unsaved = unsavedChanges(() => this.formData, 'Profile settings');
  readonly serverErrorMessagesByField = signal<Partial<Record<keyof ProfileForm, string>>>({});
  private trimmedUsernameInputSubject = new Subject<string>();

  constructor() {
    this.trimmedUsernameInputSubject
      .pipe(
        switchMap((username) =>
          FIELD_CHECKS.username(username) || username.toLowerCase() === this.saved.username.toLowerCase()
            ? of(null)
            : checkUsernameAvailability(this.authService, username),
        ),
        takeUntilDestroyed(),
      )
      .subscribe((errors) => {
        const message: unknown = errors?.['usernameRefused'];
        if (typeof message === 'string') this.serverErrorMessagesByField.update((messages) => ({ ...messages, username: message }));
      });
  }

  themeOptions: readonly { label: string; value: ThemePreference }[] = [
    { label: 'System', value: 'system' },
    { label: 'Light', value: 'light' },
    { label: 'Dark', value: 'dark' },
  ];

  setTheme(preference: ThemePreference): void {
    this.theme.set(preference);
  }

  ngOnInit(): void {
    this.showConnectOutcome();
    this.loadSettings();
  }

  private showConnectOutcome(): void {
    const query = this.route.snapshot.queryParamMap;
    if (query.get('connected')) {
      this.successMessage.set('Account connected.');
    }
    const error = query.get('connect_error');
    if (error) {
      this.errorMessage.set(CONNECT_ERRORS[error] ?? CONNECT_ERRORS['failed']);
    }
  }

  connectProvider(id: string): void {
    window.location.href = `${environment.apiUrl}/user/identities/${encodeURIComponent(id)}/connect`;
  }

  disconnectProvider(id: string): void {
    this.disconnecting.set(id);
    this.errorMessage.set(null);
    this.successMessage.set(null);
    this.userService.disconnectLoginProvider(id).subscribe({
      next: () => {
        this.disconnecting.set(null);
        this.notify.success('Account disconnected');
        this.loadSettings();
      },
      error: (error: unknown) => {
        this.disconnecting.set(null);
        this.notify.failure('Failed to disconnect account', error);
      },
    });
  }

  loadSettings(): void {
    this.loading.set(true);
    this.loadError.set(null);
    this.userService.getUserSettings().subscribe({
      next: (settings) => {
        this.isOidc.set(settings.is_oidc);
        this.isManaged.set(settings.managed);
        this.hasPassword.set(settings.has_password);
        this.loginProviders.set(settings.login_providers);
        this.savedUsername.set(settings.username);
        this.pendingEmail.set(settings.pending_email ?? null);
        this.saved = { username: settings.username, name: settings.name, email: settings.email };
        this.formData = { ...this.saved };
        this.unsaved.mark();
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.loadError.set(error);
        this.loading.set(false);
      },
    });
  }

  canDeactivate() {
    return this.unsaved.canLeave();
  }

  fieldError(field: keyof ProfileForm): string | null {
    const value = this.formData[field].trim();
    if (value === this.saved[field]) return null;
    return FIELD_CHECKS[field](value) ?? this.serverErrorMessagesByField()[field] ?? null;
  }

  clearFieldServerErrorAndStartUsernameCheck(field: keyof ProfileForm): void {
    this.serverErrorMessagesByField.update(({ [field]: _, ...rest }) => rest);
    if (field === 'username') this.trimmedUsernameInputSubject.next(this.formData.username.trim());
  }

  needsCurrentPassword(): boolean {
    return this.hasPassword() && this.formData.email.trim() !== this.saved.email;
  }

  changePassword(): void {
    if (this.changingPassword() || !this.currentPassword || !this.newPassword) return;
    this.changingPassword.set(true);
    this.userService.changePassword({ current_password: this.currentPassword, new_password: this.newPassword }).subscribe({
      next: () => {
        this.changingPassword.set(false);
        this.currentPassword = '';
        this.newPassword = '';
        this.notify.success('Password changed');
      },
      error: (error: unknown) => {
        this.changingPassword.set(false);
        this.notify.failure('Failed to change password', error);
      },
    });
  }

  canSave(): boolean {
    if (this.needsCurrentPassword() && !this.confirmEmailPassword) return false;
    return !this.saving() && !this.isProfileReadOnly() && this.unsaved.changed() && FIELDS.every((field) => !this.fieldError(field));
  }

  saveSettings(): void {
    if (!this.canSave()) return;
    const values: ProfileForm = {
      username: this.formData.username.trim(),
      name: this.formData.name.trim(),
      email: this.formData.email.trim(),
    };
    const patch: PatchUserSettingsRequest = {};
    for (const field of FIELDS) {
      if (values[field] !== this.saved[field]) patch[field] = values[field];
    }
    const settle = () => {
      this.saved = values;
      this.formData = { ...values };
      this.savedUsername.set(values.username);
      this.unsaved.mark();
    };
    if (Object.keys(patch).length === 0) return settle();
    if (this.needsCurrentPassword()) patch.current_password = this.confirmEmailPassword;
    this.saving.set(true);
    this.errorMessage.set(null);
    this.successMessage.set(null);
    this.userService.updateUserSettings(patch).subscribe({
      next: () => {
        this.saving.set(false);
        settle();
        this.confirmEmailPassword = '';
        if (patch.email) this.loadSettings();
        this.notify.success('Profile saved');
        this.authService.reloadUser();
      },
      error: (error: unknown) => {
        this.saving.set(false);
        const field = error instanceof ApiError && error.code ? apiErrorCodeToFormFieldName[error.code] : undefined;
        if (field && error instanceof ApiError) {
          this.serverErrorMessagesByField.update((messages) => ({ ...messages, [field]: error.message }));
          this.revealFirstInvalid(() => this.host.nativeElement);
          return;
        }
        this.notify.failure('Failed to save profile', error);
      },
    });
  }

  openDeleteDialog(): void {
    this.deletePassword = '';
    this.deleteUsernameConfirm = '';
    this.deleteError.set(null);
    this.showDeleteDialog.set(true);
  }

  deleteAccount(): void {
    this.deleting.set(true);
    this.deleteError.set(null);
    const body = !this.hasPassword()
      ? { confirm_username: this.deleteUsernameConfirm }
      : { password: this.deletePassword };
    this.userService.deleteUser(body).subscribe({
      next: () => this.authService.forgetDeletedAccountAndGoToSignInPage(),
      error: (error: unknown) => {
        this.deleting.set(false);
        this.deleteError.set(apiErrorMessage(error, 'Failed to delete account.'));
        const confirmation = this.document.querySelector<HTMLInputElement>(
          this.hasPassword() ? '#confirm-password' : '#confirm-username',
        );
        confirmation?.focus();
        confirmation?.select();
      },
    });
  }
}
