/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, OnInit, computed, effect, inject, signal, untracked, ChangeDetectionStrategy } from '@angular/core';
import { CommonModule } from '@angular/common';
import {
  FormBuilder,
  FormControl,
  FormGroup,
  ReactiveFormsModule,
  Validators,
} from '@angular/forms';
import { ActivatedRoute, Router, RouterLink } from '@angular/router';
import { ApiError, ApiService, apiErrorMessage } from '@core/services/api.service';
import { apiPath } from '@core/services/api-path';
import { AuthService } from '@core/services/auth.service';
import { ConfigService } from '@core/services/config.service';
import { CliDeviceInfoResponse } from '@core/models';
import { take } from 'rxjs';
import {
  ButtonComponent,
  CheckboxComponent,
  FormFieldComponent,
  IconComponent,
  InputDirective,
  LogoComponent,
  MessageBannerComponent,
} from '@gradient/ui/ui';
import { links } from '@shared/routing';
import { CurrentTimeSignal, serverTime } from '@shared/text';

export function formatCliConfirmationCode(raw: string): string {
  const characters = raw.toUpperCase().replace(/[\s-]/g, '');
  return characters.length === 8 ? `${characters.slice(0, 4)}-${characters.slice(4)}` : characters;
}

@Component({
  selector: 'app-cli-authorize',
  standalone: true,
  imports: [CommonModule, ReactiveFormsModule, RouterLink, ButtonComponent, CheckboxComponent, IconComponent, FormFieldComponent, InputDirective, MessageBannerComponent, LogoComponent],
  templateUrl: './cli-authorize.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './cli-authorize.component.scss',
})
export class CliAuthorizeComponent implements OnInit {
  private fb = inject(FormBuilder);
  private api = inject(ApiService);
  protected readonly auth = inject(AuthService);
  private route = inject(ActivatedRoute);
  private router = inject(Router);
  private config = inject(ConfigService);
  private clock = inject(CurrentTimeSignal);

  form: FormGroup;
  readonly allowSuperuser = new FormControl(false, { nonNullable: true });
  info = signal<CliDeviceInfoResponse | null>(null);
  loading = signal(true);
  submitting = signal(false);
  status = signal<'pending' | 'authorized' | 'denied'>('pending');
  errorMessage = signal<string | null>(null);
  cliConfirmationCodeRemainingTimeText = computed(() => {
    const info = this.info();
    if (!info) return null;
    const seconds = Math.ceil((serverTime(info.expires_at).getTime() - this.clock.currentTimeMilliseconds()) / 1000);
    if (seconds <= 0) return null;
    return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`;
  });
  get logoUrl() { return this.config.logoUrl; }
  protected readonly links = links;

  constructor() {
    this.form = this.fb.group({
      userCode: ['', [Validators.required]],
    });
    effect(() => {
      if (this.info() && this.status() === 'pending' && !this.cliConfirmationCodeRemainingTimeText()) {
        untracked(() => this.showRequestFailureAndReturnToCodeForm('The code has expired. Run gradient login again.'));
      }
    });
  }

  ngOnInit(): void {
    const addressWithoutCode = this.router.parseUrl(this.router.url);
    delete addressWithoutCode.queryParams['code'];
    if (this.route.snapshot.queryParamMap.has('code')) {
      void this.router.navigateByUrl(addressWithoutCode, { replaceUrl: true });
    }

    this.auth.initialized$.pipe(take(1)).subscribe(() => {
      if (!this.auth.isAuthenticated()) {
        this.router.navigateByUrl(links.login(this.router.serializeUrl(addressWithoutCode)));
        return;
      }
      this.loading.set(false);
    });
  }

  private lookup(userCode: string): void {
    this.loading.set(true);
    this.errorMessage.set(null);
    this.allowSuperuser.setValue(false);
    this.api
      .get<CliDeviceInfoResponse>(apiPath`auth/cli/info?user_code=${userCode}`)
      .subscribe({
        next: (info) => {
          this.info.set(info);
          this.loading.set(false);
        },
        error: (e: unknown) => {
          this.errorMessage.set(
            e instanceof ApiError && e.status === 404 ? 'Unknown or expired code. Run gradient login again.' : apiErrorMessage(e, 'Invalid or expired code.'),
          );
          this.loading.set(false);
        },
      });
  }

  onLookup(): void {
    const code = formatCliConfirmationCode(this.form.value.userCode ?? '');
    if (code) {
      this.form.patchValue({ userCode: code });
      this.lookup(code);
    }
  }

  clearCodeLookupAndShowCodeForm(): void {
    this.info.set(null);
    this.status.set('pending');
    this.errorMessage.set(null);
    this.form.reset({ userCode: '' });
  }

  authorize(): void {
    const userCode = this.info()?.user_code;
    if (!userCode || this.submitting()) return;
    this.submitting.set(true);
    this.errorMessage.set(null);
    this.api.post(apiPath`auth/cli/authorize`, { user_code: userCode, allow_superuser: this.allowSuperuser.value }).subscribe({
      next: () => {
        this.submitting.set(false);
        this.status.set('authorized');
      },
      error: (e: unknown) => this.showRequestFailureAndReturnToCodeForm(`Couldn't approve CLI session: ${apiErrorMessage(e, 'The server rejected the request.')}`),
    });
  }

  deny(): void {
    const userCode = this.info()?.user_code;
    if (!userCode || this.submitting()) return;
    this.submitting.set(true);
    this.errorMessage.set(null);
    this.api.post(apiPath`auth/cli/deny`, { user_code: userCode }).subscribe({
      next: () => {
        this.submitting.set(false);
        this.status.set('denied');
      },
      error: (e: unknown) => this.showRequestFailureAndReturnToCodeForm(`Couldn't reject the CLI session: ${apiErrorMessage(e, 'The server rejected the request.')}`),
    });
  }

  private showRequestFailureAndReturnToCodeForm(message: string): void {
    this.submitting.set(false);
    this.info.set(null);
    this.errorMessage.set(message);
  }
}
