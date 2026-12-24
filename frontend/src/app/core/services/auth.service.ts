/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, signal, computed, inject } from '@angular/core';
import { Router, UrlTree } from '@angular/router';
import { BehaviorSubject, EMPTY, Observable, filter, of, take, throwError } from 'rxjs';
import { tap, switchMap, finalize, catchError, map, shareReplay } from 'rxjs/operators';
import { ApiError, ApiService } from './api.service';
import { apiPath } from './api-path';
import { NotifyService } from './notify.service';
import { MakeUserRequest, PasswordResetRequest, ResetPasswordRequest, UserInfoResponse } from '@core/models';
import { asSectionRequest, asSessionProbe } from '@core/interceptors/request-context';
import { links, type LoginReason } from '@shared/routing';
import { removeSavedConnectRepositoryWizardInput } from '@shared/git-host-connections/connect-repository-wizard-unfinished-input-session-storage';

const SIGNED_OUT_KEY = 'gradient-signed-out';

const indicatesSignedOut = (error: unknown): boolean => error instanceof ApiError && [401, 403].includes(error.status);

@Injectable({ providedIn: 'root' })
export class AuthService {
  private api = inject(ApiService);
  private router = inject(Router);
  private notify = inject(NotifyService);

  private userSignal = signal<UserInfoResponse | null>(null);
  private loadingSignal = signal(false);
  private startupSessionCookieWasRejected = false;

  // Emits true once the initial auth check is done (regardless of outcome)
  private initializedSubject = new BehaviorSubject(false);
  initialized$ = this.initializedSubject.asObservable().pipe(filter(v => v), take(1));

  // True when the last probe never reached the server, so the session state is
  // unknown rather than absent.
  private unreachableSignal = signal(false);

  user = this.userSignal.asReadonly();
  loading = this.loadingSignal.asReadonly();
  serverUnreachable = this.unreachableSignal.asReadonly();
  isAuthenticated = computed(() => !!this.userSignal());

  private sessionCheck?: Observable<boolean>;

  constructor() {
    this.initializeAuth();
    globalThis.addEventListener?.('storage', (event: StorageEvent) => {
      if (event.key === SIGNED_OUT_KEY && this.isAuthenticated()) {
        this.forget();
        this.toLogin(this.router.url);
      }
    });
  }

  private initializeAuth(): void {
    this.loadUser(() => this.initializedSubject.next(true));
  }

  /**
   * Login with username/password
   */
  login(loginname: string, password: string, rememberMe: boolean) {
    this.loadingSignal.set(true);

    return this.api
      .post<string>(apiPath`auth/basic/login`, {
        loginname,
        password,
        remember_me: rememberMe,
      }, asSectionRequest())
      .pipe(
        switchMap(() => this.fetchUserOrFailWhenSessionCookieMissing()),
        finalize(() => this.loadingSignal.set(false))
      );
  }

  /**
   * Register a new user
   */
  register(data: MakeUserRequest) {
    this.loadingSignal.set(true);

    return this.api
      .post(apiPath`auth/basic/register`, data)
      .pipe(finalize(() => this.loadingSignal.set(false)));
  }

  verifyEmail(token: string) {
    return this.api.get<string>(apiPath`auth/verify-email?token=${token}`);
  }

  resendVerificationEmail(username: string) {
    return this.api.post<string>(apiPath`auth/resend-verification`, { username });
  }

  requestPasswordReset(data: PasswordResetRequest) {
    return this.api.post<string>(apiPath`auth/password-reset/request`, data);
  }

  resetPassword(data: ResetPasswordRequest) {
    return this.api.post<string>(apiPath`auth/password-reset`, data, asSectionRequest());
  }

  /**
   * Check if username is available
   */
  checkUsername(username: string) {
    return this.api.post<boolean>(apiPath`auth/check-username`, { username }, asSectionRequest());
  }

  /**
   * Logout the current user
   */
  logout(returnUrl?: string) {
    return this.api.post(apiPath`auth/logout`, {}, asSessionProbe()).pipe(
      catchError((error: unknown) => (indicatesSignedOut(error) ? of(null) : throwError(() => error))),
      tap(() => {
        this.forget();
        localStorage.setItem(SIGNED_OUT_KEY, String(Date.now()));
        this.router.navigate(['/account/login'], returnUrl ? { queryParams: { next: returnUrl } } : {});
      }),
      catchError((error: unknown) => {
        this.notify.failure('Sign-out failed, you are still signed in', error);
        return EMPTY;
      }),
    );
  }

  forgetDeletedAccountAndGoToSignInPage(): void {
    this.forget();
    localStorage.setItem(SIGNED_OUT_KEY, String(Date.now()));
    this.router.navigateByUrl(links.login(null, 'deleted'));
  }

  sessionLost(returnUrl: string): void {
    this.toLogin(returnUrl, this.forgetSignedInUserAndDropSessionReturningExpiredIfSessionExisted());
  }

  forgetRejectedSessionAndGetSignInPageUrl(returnUrl: string): UrlTree {
    return links.login(returnUrl, this.forgetSignedInUserAndDropSessionReturningExpiredIfSessionExisted());
  }

  private forgetSignedInUserAndDropSessionReturningExpiredIfSessionExisted(): 'expired' | undefined {
    const wasSignedIn = this.isAuthenticated();
    const expired = wasSignedIn || this.startupSessionCookieWasRejected;
    this.forget();
    if (wasSignedIn) this.api.post(apiPath`auth/logout`, {}, asSessionProbe()).subscribe({ error: () => undefined });
    return expired ? 'expired' : undefined;
  }

  stillSignedIn(): Observable<boolean> {
    this.sessionCheck ??= this.api.get<UserInfoResponse | null>(apiPath`user`, asSessionProbe()).pipe(
      map((user) => user !== null),
      catchError((error: unknown) => of(!indicatesSignedOut(error))),
      finalize(() => (this.sessionCheck = undefined)),
      shareReplay(1),
    );
    return this.sessionCheck;
  }

  getSignInPageUrl(next: string): UrlTree {
    return links.login(next, this.startupSessionCookieWasRejected ? 'expired' : undefined);
  }

  private forget(): void {
    this.startupSessionCookieWasRejected = false;
    this.userSignal.set(null);
    removeSavedConnectRepositoryWizardInput();
  }

  private toLogin(returnUrl: string, reason?: LoginReason): void {
    const pending = this.router.currentNavigation()?.finalUrl;
    const target = pending ? this.router.serializeUrl(pending) : this.router.url;
    if (target.startsWith('/account/')) return;
    const carry = returnUrl && returnUrl !== '/' && !returnUrl.startsWith('/account/');
    const queryParams = { ...(carry ? { next: returnUrl } : {}), ...(reason ? { reason } : {}) };
    this.router.navigate(['/account/login'], Object.keys(queryParams).length ? { queryParams } : {});
  }

  /**
   * Load user information from API
   */
  private loadUser(onComplete?: () => void): void {
    this.probe().subscribe(() => onComplete?.());
  }

  /// Probes `/user` and records what it learned. An unreachable server says
  /// nothing about the session, so forgetting it here is what would turn an
  /// outage into a login screen; the state stays unknown until a real answer
  /// comes back.
  private probe(): Observable<boolean> {
    return this.api.get<UserInfoResponse | null>(apiPath`user`, asSessionProbe()).pipe(
      tap((user) => {
        this.userSignal.set(user);
        this.unreachableSignal.set(false);
        this.startupSessionCookieWasRejected = false;
      }),
      map((user) => user !== null),
      catchError((error: unknown) => {
        const signedOut = indicatesSignedOut(error);
        this.unreachableSignal.set(!signedOut);
        this.startupSessionCookieWasRejected = signedOut;
        if (signedOut) this.userSignal.set(null);
        return of(false);
      })
    );
  }

  /// Repeats the probe after an outage, so a guard does not decide on an answer
  /// that never arrived.
  resolveSession(): Observable<boolean> {
    if (!this.unreachableSignal()) {
      return of(this.isAuthenticated());
    }
    return this.probe();
  }

  /**
   * Complete login after an external flow (e.g. OIDC callback).
   * The cookie is already set by the backend redirect; just load the user.
   */
  loginWithCookie(): Observable<UserInfoResponse> {
    return this.fetchUserOrFailWhenSessionCookieMissing();
  }

  private fetchUserOrFailWhenSessionCookieMissing(): Observable<UserInfoResponse> {
    return this.api.get<UserInfoResponse | null>(apiPath`user`).pipe(
      map((user) => {
        if (user === null) {
          throw new ApiError('Sign-in succeeded, but the browser did not store the session cookie. Allow cookies for this site, then sign in again.', 401);
        }
        return user;
      }),
      tap((user) => this.userSignal.set(user)),
    );
  }

  /**
   * Manually reload user data
   */
  reloadUser(): void {
    if (this.isAuthenticated()) {
      this.loadUser();
    }
  }
}
