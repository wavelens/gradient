/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, OnInit, computed, inject, signal } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute, Router } from '@angular/router';
import {
  AutoCompleteComponent,
  ButtonComponent,
  FormFieldComponent,
  LoadStateComponent,
  PageLayoutComponent,
  type AutoCompleteSuggestion,
} from '@gradient/ui/ui';
import type { RevokedUserAccessCounts, UserAccessSummary } from '@core/models';
import { AdminService } from '@core/services/admin.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NotifyService } from '@core/services/notify.service';
import { UserService } from '@core/services/user.service';
import { formatMemberNameForAutocompleteSuggestion } from '@shared/access';
import { UserAccessSummarySectionsComponent } from '@shared/access/user-access-summary-sections.component';
import { ConfirmService } from '@shared/confirm';
import { links } from '@shared/routing';
import { plural } from '@shared/text';

export function formatRevokedAccessCountsText(counts: RevokedUserAccessCounts): string {
  return [
    plural(counts.projects, 'project'),
    plural(counts.caches, 'cache'),
    plural(counts.teams, 'team'),
    plural(counts.invitations, 'invitation'),
    plural(counts.sessions, 'session'),
    plural(counts.keys, 'key'),
  ].join(', ');
}

@Component({
  selector: 'app-admin-user-access',
  standalone: true,
  imports: [
    FormsModule,
    AutoCompleteComponent,
    ButtonComponent,
    FormFieldComponent,
    LoadStateComponent,
    PageLayoutComponent,
    UserAccessSummarySectionsComponent,
  ],
  changeDetection: ChangeDetectionStrategy.Eager,
  template: `
    <gr-page-layout
      width="settings"
      [breadcrumb]="breadcrumb()"
      [title]="username() || 'User access'"
    >
      @if (summary()?.active === false) {
        <button slot="actions" grButton label="Activate Account" icon="check" severity="secondary" (click)="activateAccount()"></button>
      } @else if (summary() && username()) {
        <button slot="actions" grButton label="Deactivate Account" icon="block" severity="danger" (click)="confirmAndDeactivateAccount()"></button>
      }
      @if (summary() && username()) {
        <button slot="actions" grButton label="Revoke All Access" icon="person_remove" severity="danger" (click)="confirmAndRevokeAllUserAccess()"></button>
      }
      <gr-form-field label="Username" for="admin-user-access-username">
        <gr-autocomplete
          inputId="admin-user-access-username"
          [ngModel]="typedUsername()"
          (ngModelChange)="typedUsername.set($event)"
          [suggestions]="suggestions()"
          (completeMethod)="search($event)"
          [forceSelection]="false"
          (enter)="navigateToAccessPageForTypedUsername()"
        />
      </gr-form-field>
      <button grButton label="View access" icon="search" severity="secondary" (click)="navigateToAccessPageForTypedUsername()"></button>
      @if (username()) {
        <gr-load-state [loading]="loading()" [error]="loadError()" loadingMessage="Loading access..." errorTitle="Couldn't load access" (retry)="load()">
          @if (summary(); as summary) {
            <app-user-access-summary-sections [summary]="summary" />
          }
        </gr-load-state>
      }
    </gr-page-layout>
  `,
})
export class AdminUserAccessComponent implements OnInit {
  private route = inject(ActivatedRoute);
  private router = inject(Router);
  private destroyRef = inject(DestroyRef);
  private crumbs = inject(BreadcrumbsService);
  private admin = inject(AdminService);
  private users = inject(UserService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);

  username = signal('');
  typedUsername = signal('');
  suggestions = signal<AutoCompleteSuggestion[]>([]);
  summary = signal<UserAccessSummary | null>(null);
  loading = signal(false);
  loadError = signal<unknown>(null);

  breadcrumb = computed(() => {
    const user = this.username();
    return user
      ? this.crumbs.admin({ label: 'User access', link: links.userAccessPageUrl() }, { label: user })
      : this.crumbs.admin({ label: 'User access' });
  });

  ngOnInit(): void {
    this.route.paramMap.pipe(takeUntilDestroyed(this.destroyRef)).subscribe((params) => {
      const user = params.get('username') ?? '';
      this.username.set(user);
      this.typedUsername.set(user);
      this.summary.set(null);
      if (user) this.load();
    });
  }

  load(): void {
    this.loading.set(true);
    this.loadError.set(null);
    this.admin.getUserAccessToAllProjectsCachesAndTeams(this.username()).subscribe({
      next: (summary) => {
        this.summary.set(summary);
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.loadError.set(error);
        this.loading.set(false);
      },
    });
  }

  search(event: { query: string }): void {
    if (!event.query.trim()) {
      this.suggestions.set([]);
      return;
    }
    this.users.searchUsers(event.query).subscribe({
      next: (found) => this.suggestions.set(found.map(formatMemberNameForAutocompleteSuggestion)),
      error: () => this.suggestions.set([]),
    });
  }

  navigateToAccessPageForTypedUsername(): void {
    const user = this.typedUsername().trim();
    if (user) void this.router.navigateByUrl(links.userAccessPageUrl(user));
  }

  confirmAndRevokeAllUserAccess(): void {
    const user = this.username();
    this.confirm
      .confirm({
        title: 'Revoke All Access',
        target: user,
        consequence: `Revoking all access can delete ${user}'s sessions, API keys, SSH keys, status as an instance administrator, direct memberships in projects and caches, memberships in teams and pending invitations. Memberships from server configuration and from groups in the identity provider remain. The account can sign in again until admins deactivate it.`,
        confirmLabel: 'Revoke',
        failure: "Couldn't revoke access",
        severity: 'danger',
        action: () => this.admin.removeUserMembershipsAndInvitationsAndReturnCounts(user),
      })
      .subscribe((counts) => {
        this.notify.success(`Access revoked: ${formatRevokedAccessCountsText(counts)}`);
        this.load();
      });
  }

  confirmAndDeactivateAccount(): void {
    const user = this.username();
    this.confirm
      .confirm({
        title: 'Deactivate Account',
        target: user,
        consequence: `Deactivation signs ${user} out. ${user} can no longer sign in. Deactivation deletes the account's sessions, API keys and SSH keys. Re-enabling the account does not restore them.`,
        confirmLabel: 'Deactivate',
        failure: "Couldn't deactivate account",
        severity: 'danger',
        action: () => this.admin.setUserActive(user, false),
      })
      .subscribe((summary) => {
        this.notify.success('Account deactivated');
        this.summary.set(summary);
      });
  }

  activateAccount(): void {
    this.admin.setUserActive(this.username(), true).subscribe({
      next: (summary) => {
        this.notify.success('Account activated');
        this.summary.set(summary);
      },
      error: (error: unknown) => this.notify.failure("Couldn't activate account", error),
    });
  }
}
