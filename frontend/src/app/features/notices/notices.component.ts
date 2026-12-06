/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, ElementRef, OnInit, computed, inject, signal, viewChild } from '@angular/core';
import { NgTemplateOutlet } from '@angular/common';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute } from '@angular/router';
import { type NoticeResponse, type NoticeScopeRef, type NoticeSeverity, accessTo } from '@core/models';
import { ProjectAccessData } from '@core/resolvers/project-access.resolver';
import { CacheAccessData } from '@core/resolvers/cache-access.resolver';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NoticeService } from '@core/services/notice.service';
import { apiErrorMessage } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import {
  BadgeComponent,
  ButtonComponent,
  type Crumb,
  DialogComponent,
  FormFieldComponent,
  InputDirective,
  LoadStateComponent,
  MessageBannerComponent,
  MissingPermissionLoadStateError,
  PageLayoutComponent,
  RowComponent,
  RowListComponent,
  SelectButtonComponent,
  SettingsSectionComponent,
  SubmitDirective,
} from '@gradient/ui/ui';
import { createMissingPermissionLoadStateError, isViewerCacheMember, isViewerProjectMember } from '@shared/access';
import { ConfirmService } from '@shared/confirm';
import { dialogFormChangesSinceOpen, injectRevealFirstInvalid } from '@shared/forms';
import { dateTimeText, serverTime } from '@shared/text';
import { noticeLevelDisplay } from '@shared/ui';
import { ProjectSettingsNavigationComponent } from '../projects/project-settings-navigation/project-settings-navigation.component';
import { BinaryCacheSettingsNavigationComponent } from '../caches/cache-settings-navigation/cache-settings-navigation.component';

type NoticeVisibility = 'scheduled' | 'shown' | 'ended';

const titleLimit = 80;
const messageLimit = 500;
const visibilityOrder: Record<NoticeVisibility, number> = { shown: 0, scheduled: 1, ended: 2 };

const pad = (n: number) => String(n).padStart(2, '0');

function toDateTimeInputValue(at: string | null | undefined): string {
  if (!at) return '';
  const time = serverTime(at);
  return `${time.getFullYear()}-${pad(time.getMonth() + 1)}-${pad(time.getDate())}T${pad(time.getHours())}:${pad(time.getMinutes())}`;
}

function fromDateTimeInputValue(value: string): Date | null {
  if (!value) return null;
  const time = new Date(value);
  return Number.isNaN(time.getTime()) ? null : time;
}

const serverTimestamp = (time: Date) => time.toISOString().slice(0, 19);

function visibilityOf(notice: NoticeResponse, now: number): NoticeVisibility {
  if (serverTime(notice.show_from).getTime() > now) return 'scheduled';
  if (notice.show_until && serverTime(notice.show_until).getTime() <= now) return 'ended';
  return 'shown';
}

@Component({
  selector: 'app-scope-notices',
  standalone: true,
  imports: [
    BadgeComponent,
    BinaryCacheSettingsNavigationComponent,
    ButtonComponent,
    DialogComponent,
    FormFieldComponent,
    FormsModule,
    InputDirective,
    LoadStateComponent,
    MessageBannerComponent,
    NgTemplateOutlet,
    PageLayoutComponent,
    ProjectSettingsNavigationComponent,
    RowComponent,
    RowListComponent,
    SelectButtonComponent,
    SettingsSectionComponent,
    SubmitDirective,
  ],
  templateUrl: './notices.component.html',
  changeDetection: ChangeDetectionStrategy.OnPush,
  styleUrl: './notices.component.scss',
})
export class ScopeNoticesComponent implements OnInit {
  private route = inject(ActivatedRoute);
  private service = inject(NoticeService);
  private crumbs = inject(BreadcrumbsService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  private revealFirstInvalid = injectRevealFirstInvalid();
  private noticeForm = viewChild<ElementRef<HTMLElement>>('noticeForm');

  protected readonly levels = noticeLevelDisplay;
  protected readonly levelOptions = (Object.keys(noticeLevelDisplay) as NoticeSeverity[]).map((value) => ({ value, label: noticeLevelDisplay[value].label }));
  protected readonly titleLimit = titleLimit;
  protected readonly messageLimit = messageLimit;

  scope: NoticeScopeRef = { kind: 'server' };
  subtitle = '';
  breadcrumb = computed<Crumb[]>(() => {
    switch (this.scope.kind) {
      case 'project':
        return this.crumbs.projectSettings(this.scope.name);
      case 'cache':
        return this.crumbs.cacheSettings(this.scope.name);
      case 'server':
        return [];
    }
  });

  loading = signal(true);
  loadError = signal<unknown>(null);
  denied = signal<MissingPermissionLoadStateError | null>(null);
  private notices = signal<NoticeResponse[]>([]);
  private loadedAt = signal(Date.now());

  sortedNotices = computed(() => {
    const now = this.loadedAt();
    return this.notices()
      .map((notice) => ({ notice, visibility: visibilityOf(notice, now) }))
      .sort((a, b) => visibilityOrder[a.visibility] - visibilityOrder[b.visibility]);
  });

  formOpen = signal(false);
  editing = signal<NoticeResponse | null>(null);
  saving = signal(false);
  formError = signal<string | null>(null);
  attempted = signal(false);
  level = signal<NoticeSeverity>('info');
  title = signal('');
  message = signal('');
  showFrom = signal('');
  showUntil = signal('');
  formChanges = dialogFormChangesSinceOpen(() => [this.level(), this.title(), this.message(), this.showFrom(), this.showUntil()]);

  titleError = computed(() => (this.attempted() && !this.title().trim() ? 'Enter a title.' : null));
  showUntilError = computed(() => {
    const until = fromDateTimeInputValue(this.showUntil());
    if (!until) return null;
    const from = fromDateTimeInputValue(this.showFrom());
    if (from && until <= from) return 'Choose an end after the start.';
    return !this.editing() && until.getTime() <= Date.now() ? 'Choose an end in the future.' : null;
  });
  levelHint = computed(() => {
    if (this.level() !== 'urgent') return 'Users can hide the notice in their browser.';
    return this.scope.kind === 'server'
      ? "Users can't dismiss urgent notices. Urgent server notices also show on public project and cache pages, so anyone can read them."
      : "Users can't dismiss urgent notices.";
  });

  ngOnInit(): void {
    const { data, paramMap } = this.route.snapshot;
    switch (data['noticeScope']) {
      case 'project': {
        const name = paramMap.get('project') ?? '';
        this.scope = { kind: 'project', name };
        this.subtitle = 'Shown at the top of the project page.';
        break;
      }
      case 'cache': {
        const name = paramMap.get('cache') ?? this.route.parent?.snapshot.paramMap.get('cache') ?? '';
        this.scope = { kind: 'cache', name };
        this.subtitle = 'Shown at the top of the cache page.';
        break;
      }
      default:
        this.subtitle = 'Shown on the dashboard of every user. Urgent notices also show on every project and cache page.';
    }
    this.denied.set(this.missingPermission());
    this.load();
  }

  private missingPermission(): MissingPermissionLoadStateError | null {
    if (this.scope.kind === 'project') {
      const project = (this.route.snapshot.data['projectAccess'] as ProjectAccessData | undefined)?.project;
      return accessTo(project, 'manageNotices').canEdit ? null : createMissingPermissionLoadStateError('project', isViewerProjectMember(project), 'manageNotices');
    }
    if (this.scope.kind === 'cache') {
      const cache = (this.route.parent?.snapshot.data['cacheAccess'] as CacheAccessData | undefined)?.cache;
      return accessTo(cache, 'manageCacheNotices').canEdit ? null : createMissingPermissionLoadStateError('cache', isViewerCacheMember(cache), 'manageCacheNotices');
    }
    return null;
  }

  load(): void {
    if (this.denied()) {
      this.loading.set(false);
      return;
    }
    this.loading.set(true);
    this.loadError.set(null);
    this.service.list(this.scope).subscribe({
      next: (notices) => {
        this.loadedAt.set(Date.now());
        this.notices.set(notices);
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.loadError.set(error);
        this.loading.set(false);
      },
    });
  }

  visibilityText(notice: NoticeResponse, visibility: NoticeVisibility): string {
    const until = notice.show_until ? dateTimeText(notice.show_until) : null;
    switch (visibility) {
      case 'scheduled':
        return `Shows from ${dateTimeText(notice.show_from)}${until ? ` until ${until}` : ''}`;
      case 'ended':
        return `Ended ${until}`;
      case 'shown':
        return `Shown since ${dateTimeText(notice.show_from)} · ${until ? `until ${until}` : 'until deleted'}`;
    }
  }

  openForm(notice: NoticeResponse | null): void {
    this.editing.set(notice);
    this.formError.set(null);
    this.attempted.set(false);
    this.level.set(notice?.level ?? 'info');
    this.title.set(notice?.title ?? '');
    this.message.set(notice?.message ?? '');
    this.showFrom.set(toDateTimeInputValue(notice?.show_from));
    this.showUntil.set(toDateTimeInputValue(notice?.show_until));
    this.formChanges.mark();
    this.formOpen.set(true);
  }

  save(): void {
    if (this.saving()) return;
    this.attempted.set(true);
    if (this.titleError() || this.showUntilError()) {
      this.revealFirstInvalid(() => this.noticeForm()?.nativeElement);
      return;
    }
    const target = this.editing();
    const from = fromDateTimeInputValue(this.showFrom()) ?? (target ? new Date() : null);
    const until = fromDateTimeInputValue(this.showUntil());
    const body = {
      level: this.level(),
      title: this.title().trim(),
      message: this.message().trim(),
      ...(from ? { show_from: serverTimestamp(from) } : {}),
      show_until: until ? serverTimestamp(until) : null,
    };
    this.saving.set(true);
    this.formError.set(null);
    const request = target ? this.service.update(this.scope, target.id, body) : this.service.create(this.scope, body);
    request.subscribe({
      next: () => {
        this.saving.set(false);
        this.formOpen.set(false);
        this.notify.success(target ? 'Notice saved' : 'Notice created');
        this.load();
      },
      error: (err: unknown) => {
        this.saving.set(false);
        this.formError.set(apiErrorMessage(err, 'Saving the notice failed.'));
      },
    });
  }

  delete(notice: NoticeResponse): void {
    this.confirm
      .confirm({
        title: 'Delete notice',
        target: notice.title,
        consequence: "Delete the notice from all users. This action can't be undone.",
        confirmLabel: 'Delete',
        failure: "Couldn't delete the notice",
        action: () => this.service.delete(this.scope, notice.id),
      })
      .subscribe(() => {
        this.notify.success('Notice deleted');
        this.load();
      });
  }
}
