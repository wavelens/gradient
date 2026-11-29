/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject, signal } from '@angular/core';
import { HttpClient } from '@angular/common/http';
import { firstValueFrom, retry, timer } from 'rxjs';
import { environment } from '@environments/environment';
import { CreatePermission, GiteaOAuthAppConfig, LoginProviderInfo, ServerConfig } from '@core/models';

const serverConfigLoadExtraAttemptCount = 3;
const startupConfigFetchBaseDelayMilliseconds = 500;

@Injectable({ providedIn: 'root' })
export class ConfigService {
  private http = inject(HttpClient);
  private readonly fetchFailed = signal(false);

  readonly serverConfigFetchFailedAfterRetries = this.fetchFailed.asReadonly();

  backendVersion = '';
  backendCommit: string | null = null;
  frontendVersion = environment.version;
  oidcEnabled = false;
  loginProviders: LoginProviderInfo[] = [];
  passwordLoginEnabled = true;
  registrationDisabled = false;
  emailVerificationEnabled = false;
  smtpEnabled = false;
  createProject: CreatePermission = 'everyone';
  createCache: CreatePermission = 'everyone';
  createTeam: CreatePermission = 'everyone';
  githubAppEnabled = false;
  githubAppPageUrl: string | null = null;
  githubAppInstallUrl: string | null = null;
  giteaOauthAppConfig: GiteaOAuthAppConfig | null = null;
  sshEnabled = false;
  sshPort: number | null = null;
  gradientCiEnabled = false;
  gradientCiUrl = 'https://servers.gradient.ci';
  serveUrl = globalThis.location?.origin ?? '';
  logoUrl: string | null = null;
  execEnabled = false;
  publicListing = true;
  maxKeepEvaluationsPerTask: number | null = null;
  maxCachedNarStorageGb: number | null = null;
  allowedLoginNextHosts: string[] = [];
  termsOfUseUrl: string | null = null;
  privacyPolicyUrl: string | null = null;
  imprintUrl: string | null = null;
  illegalContentReportUrl: string | null = null;

  get apiBaseUrl(): string {
    return `${this.serveUrl}${environment.apiUrl}`;
  }

  canCreate(permission: CreatePermission, isSuperuser: boolean): boolean {
    switch (permission) {
      case 'everyone':
        return true;
      case 'superusers':
        return isSuperuser;
      default:
        return false;
    }
  }

  load(): Promise<void> {
    return firstValueFrom(
      this.http.get<{ error: boolean; message: ServerConfig }>(`${environment.apiUrl}/config`).pipe(
        retry({
          count: serverConfigLoadExtraAttemptCount,
          delay: (_error, attempt) => timer(startupConfigFetchBaseDelayMilliseconds * 2 ** (attempt - 1)),
        }),
      ),
    )
      .then((res) => {
        if (res.error) {
          this.fetchFailed.set(true);
        } else {
          this.backendVersion = res.message.version;
          this.backendCommit = res.message.commit ?? null;
          this.oidcEnabled = res.message.oidc_enabled;
          this.loginProviders = res.message.login_providers;
          this.passwordLoginEnabled = res.message.password_login_enabled;
          this.registrationDisabled = !res.message.registration_enabled;
          this.emailVerificationEnabled = res.message.email_verification_enabled;
          this.smtpEnabled = res.message.smtp_enabled;
          this.createProject = res.message.create_project ?? 'everyone';
          this.createCache = res.message.create_cache ?? 'everyone';
          this.createTeam = res.message.create_team ?? 'everyone';
          this.githubAppEnabled = res.message.github_app_enabled ?? false;
          this.githubAppPageUrl = res.message.github_app_page_url ?? null;
          this.githubAppInstallUrl = res.message.github_app_install_url ?? null;
          this.giteaOauthAppConfig = res.message.gitea_oauth_app ?? null;
          this.sshEnabled = res.message.ssh_enabled ?? false;
          this.sshPort = res.message.ssh_port ?? null;
          this.gradientCiEnabled = res.message.gradient_ci_enabled ?? false;
          this.gradientCiUrl = res.message.gradient_ci_url ?? this.gradientCiUrl;
          this.serveUrl = res.message.serve_url?.replace(/\/+$/, '') || this.serveUrl;
          this.logoUrl = res.message.logo_url ?? null;
          this.termsOfUseUrl = res.message.terms_of_use_url ?? null;
          this.privacyPolicyUrl = res.message.privacy_policy_url ?? null;
          this.imprintUrl = res.message.imprint_url ?? null;
          this.illegalContentReportUrl = res.message.illegal_content_report_url ?? null;
          this.execEnabled = res.message.exec_enabled;
          this.publicListing = res.message.public_listing;
          this.maxKeepEvaluationsPerTask = res.message.max_keep_evaluations_per_task ?? null;
          this.maxCachedNarStorageGb = res.message.max_cached_nar_storage_gb ?? null;
          this.allowedLoginNextHosts = (res.message.allowed_login_next_hosts ?? [])
            .map((host) => host.trim().toLowerCase())
            .filter(Boolean);
        }
      })
      .catch(() => this.fetchFailed.set(true));
  }
}
