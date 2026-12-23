/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import {
  ChangeDetectionStrategy,
  Component,
  ElementRef,
  Injector,
  OnInit,
  afterNextRender,
  booleanAttribute,
  computed,
  inject,
  input,
  output,
  signal,
  viewChild,
} from '@angular/core';
import { FormsModule } from '@angular/forms';
import { catchError, of } from 'rxjs';
import { ApiError, apiErrorMessage } from '@core/services/api.service';
import { ApiKeyRequests } from '@core/services/api-key-requests';
import { CachesService } from '@core/services/caches.service';
import { ConfigService } from '@core/services/config.service';
import { NotifyService } from '@core/services/notify.service';
import {
  ApiKeyCachePermission,
  ApiKeyInfo,
  ApiKeyVisibleProjectsAndCachesWithPermissionsResponse,
  CreateApiKeyRequest,
  PatchApiKeyRequest,
  PermissionEntry,
  ProjectPermissions,
} from '@core/models';
import {
  BadgeComponent,
  ButtonComponent,
  CopyFieldComponent,
  DialogComponent,
  DividerComponent,
  FormFieldComponent,
  InputDirective,
  LoadStateComponent,
  MenuButtonComponent,
  type MenuItem,
  RowComponent,
  RowListComponent,
  TooltipDirective,
} from '@gradient/ui/ui';
import { ItemSettingsButtonComponent, ServerConfigurationManagedLockButtonComponent } from '@shared/access';
import { ConfirmService } from '@shared/confirm';
import { CreateCacheDialogComponent, dialogFormChangesSinceOpen, fieldChecks, injectCanCreateCache, injectRevealFirstInvalid, isIpNetwork, splitLines } from '@shared/forms';
import {
  buildGradientCliInstallNetrcCommand,
  buildNetrcEntryForServerUrl,
  buildNixConfCacheSubstituterAndKeyLines,
  type CacheClientSetupTexts,
  serverTime,
  ServerTimestampToLocalDateTimePipe,
  summarizePermissions,
} from '@shared/text';
import {
  ApiKeyTargetPermissionsComponent,
  PermissionPickerComponent,
  type PermissionsSelection,
  type PermissionTargetOption,
  type TargetPermissions,
  toPermissionsSelection,
} from '@shared/ui';

type AccessFields = Required<Pick<CreateApiKeyRequest, 'permissions' | 'cache_permissions' | 'projects' | 'caches'>>;

interface AccessBadge {
  text: string;
  title: string;
}

const projectDefaults = ['viewProject'];
const cacheDefaults = ['viewCache', 'readStore'];
const noTargets: PermissionsSelection = { mode: 'none', all: [], targets: [] };

const sameList = (a: readonly string[], b: readonly string[]): boolean => a.length === b.length && a.every((value) => b.includes(value));

function apiKeyListsEqual(a: readonly TargetPermissions[], b: readonly TargetPermissions[]): boolean {
  return a.length === b.length && a.every((row) => b.some((other) => other.name === row.name && sameList(other.permissions, row.permissions)));
}

const projectRows = (rows: readonly ProjectPermissions[]): TargetPermissions[] => rows.map((row) => ({ name: row.project, permissions: row.permissions }));
const cacheRows = (rows: readonly ApiKeyCachePermission[]): TargetPermissions[] => rows.map((row) => ({ name: row.cache, permissions: row.permissions }));
const toRecord = (ids: readonly string[]): Record<string, boolean> => Object.fromEntries(ids.map((id) => [id, true]));

function getTargetBadgeText(label: string, all: readonly string[], names: readonly string[], limit = 2): string | null {
  const shown = names.slice(0, limit).join(', ') + (names.length > limit ? ` +${names.length - limit}` : '');
  if (all.length && names.length) return `All ${label} + ${shown}`;
  if (all.length) return `All ${label}`;
  return names.length ? `${label}: ${shown}` : null;
}

function keyChanges(key: ApiKeyInfo, name: string, next: AccessFields, allowedIps: string[]): PatchApiKeyRequest {
  const patch: PatchApiKeyRequest = {};
  if (name !== key.name) patch.name = name;
  if (!sameList(next.permissions, key.permissions)) patch.permissions = next.permissions;
  if (!sameList(next.cache_permissions, key.cache_permissions)) patch.cache_permissions = next.cache_permissions;
  if (!apiKeyListsEqual(projectRows(next.projects), projectRows(key.projects))) patch.projects = next.projects;
  if (!apiKeyListsEqual(cacheRows(next.caches), cacheRows(key.caches))) patch.caches = next.caches;
  if (!sameList(allowedIps, key.allowed_ips ?? [])) patch.allowed_ips = allowedIps;
  return patch;
}

@Component({
  selector: 'app-api-key-list',
  standalone: true,
  imports: [
    ApiKeyTargetPermissionsComponent,
    BadgeComponent,
    ButtonComponent,
    CopyFieldComponent,
    CreateCacheDialogComponent,
    DialogComponent,
    DividerComponent,
    FormFieldComponent,
    FormsModule,
    InputDirective,
    ItemSettingsButtonComponent,
    LoadStateComponent,
    MenuButtonComponent,
    PermissionPickerComponent,
    RowComponent,
    RowListComponent,
    ServerConfigurationManagedLockButtonComponent,
    ServerTimestampToLocalDateTimePipe,
    TooltipDirective,
  ],
  templateUrl: './api-key-list.component.html',
  styles: `
    @use '@gradient/ui/styles/variables' as *;
    .api-key-meta { display: flex; flex: 1 1 100%; flex-direction: column; gap: $spacing-xs; min-width: 0; }
    .key-access { display: flex; flex-direction: column; gap: $spacing-md; }
    @media (min-width: $breakpoint-md) {
      .two-column-dialog-body { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); column-gap: $spacing-lg; align-items: start; }
      .two-column-dialog-body :is(.two-column-dialog-body__wide, .gr-form-aside) { grid-column: 1 / -1; }
    }
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ApiKeyListComponent implements OnInit {
  requests = input.required<ApiKeyRequests>();
  projects = input<readonly PermissionTargetOption[] | null>([]);
  caches = input<readonly PermissionTargetOption[] | null>([]);
  allowAllProjectsAndCaches = input(true, { transform: booleanAttribute });
  fixedProjectNames = input<readonly string[]>([]);
  fixedCacheNames = input<readonly string[]>([]);
  showCreateCacheButton = input(false, { transform: booleanAttribute });
  preselectedCacheName = input<string | null>(null);
  cacheCreated = output<string>();
  projectsLoadError = input<unknown>(null);
  cachesLoadError = input<unknown>(null);
  retryProjectsLoad = output<void>();
  retryCachesLoad = output<void>();

  private cachesService = inject(CachesService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  private host = inject<ElementRef<HTMLElement>>(ElementRef);
  private injector = inject(Injector);
  protected config = inject(ConfigService);
  protected canCreateCache = injectCanCreateCache();
  private revealFirstInvalid = injectRevealFirstInvalid();
  private keyForm = viewChild<ElementRef<HTMLElement>>('keyForm');

  protected readonly summarizePermissions = summarizePermissions;
  loading = signal(true);
  loadError = signal<unknown>(null);
  creating = signal(false);
  saving = signal(false);
  keys = signal<ApiKeyInfo[]>([]);
  availablePermissions = signal<PermissionEntry[]>([]);
  availableCachePermissions = signal<PermissionEntry[]>([]);
  serverWidePermissions = signal<PermissionEntry[]>([]);
  private serverWideIds = computed(() => new Set(this.serverWidePermissions().map((permission) => permission.id)));

  showCreateCache = signal(false);
  private createForKey = false;
  showDialog = signal(false);
  editingKey = signal<ApiKeyInfo | null>(null);
  showKeyDialog = signal(false);
  createdKeyValue = signal('');
  cacheClientSetupTexts = signal<CacheClientSetupTexts | null>(null);
  isApiKeyAccessDialogVisible = signal(false);
  apiKeyWithOpenReachDialog = signal<ApiKeyInfo | null>(null);
  apiKeyVisibleProjectsAndCachesWithPermissionsResponse = signal<ApiKeyVisibleProjectsAndCachesWithPermissionsResponse | null>(null);
  apiKeyReachLoadError = signal<unknown>(null);
  errorMessage = signal<string | null>(null);
  attempted = signal(false);
  keyNameConflictError = signal<{ name: string; message: string } | null>(null);
  allowedIpsTouched = signal(false);

  formName = '';
  formExpiresInDays: number | null = null;
  formProjects = signal<PermissionsSelection>(noTargets);
  formCaches = signal<PermissionsSelection>(noTargets);
  formServerPermissions: Record<string, boolean> = {};
  formAllowedIps = '';
  formChanges = dialogFormChangesSinceOpen(() => [
    this.formName,
    this.formExpiresInDays,
    this.formProjects(),
    this.formCaches(),
    this.formServerPermissions,
    this.formAllowedIps,
  ]);
  isSpecificModeSelected = computed(() => this.formProjects().mode === 'specific' || this.formCaches().mode === 'specific');

  rowActionMenus = computed(() => new Map(this.keys().map((key) => [key.id, this.rowActionMenuFor(key)])));
  accessBadgesByKeyId = computed(() => new Map(this.keys().map((key) => [key.id, this.accessBadges(key)])));

  ngOnInit(): void {
    this.loadKeys();
    this.requests()
      .permissions()
      .subscribe({
        next: (response) => {
          this.availablePermissions.set(response.available_permissions);
          this.availableCachePermissions.set(response.availableCache);
          this.serverWidePermissions.set(this.allowAllProjectsAndCaches() ? (response.server_wide_permissions ?? []) : []);
        },
        error: () => {},
      });
    const cache = this.preselectedCacheName();
    if (cache) {
      this.openCreateDialog();
      this.formProjects.set(toPermissionsSelection([], [], this.fixedProjectNames()));
      this.formCaches.set(toPermissionsSelection([], [{ name: cache, permissions: cacheDefaults }], this.fixedCacheNames()));
      this.formChanges.mark();
    }
  }

  loadKeys(): void {
    this.loading.set(true);
    this.loadError.set(null);
    this.requests()
      .list()
      .subscribe({
        next: (keys) => {
          this.keys.set(keys);
          this.loading.set(false);
        },
        error: (error: unknown) => {
          this.loadError.set(error);
          this.loading.set(false);
        },
      });
  }

  private startSelection(fixed: readonly string[], defaults: string[], allByDefault: boolean): PermissionsSelection {
    if (fixed.length) return toPermissionsSelection([], fixed.map((name) => ({ name, permissions: defaults })), fixed);
    return allByDefault && this.allowAllProjectsAndCaches() ? { mode: 'all', all: [...defaults], targets: [] } : noTargets;
  }

  openCreateDialog(): void {
    this.editingKey.set(null);
    this.formName = '';
    this.formExpiresInDays = null;
    this.formProjects.set(this.startSelection(this.fixedProjectNames(), projectDefaults, true));
    this.formCaches.set(this.startSelection(this.fixedCacheNames(), cacheDefaults, false));
    this.formServerPermissions = {};
    this.formAllowedIps = '';
    this.resetDialogState();
  }

  openEditDialog(key: ApiKeyInfo): void {
    const serverWide = this.serverWideIds();
    this.editingKey.set(key);
    this.formName = key.name;
    this.formExpiresInDays = null;
    this.formProjects.set(toPermissionsSelection(key.permissions.filter((id) => !serverWide.has(id)), projectRows(key.projects), this.fixedProjectNames()));
    this.formCaches.set(toPermissionsSelection(key.cache_permissions, cacheRows(key.caches), this.fixedCacheNames()));
    this.formServerPermissions = toRecord(key.permissions.filter((id) => serverWide.has(id)));
    this.formAllowedIps = (key.allowed_ips ?? []).join('\n');
    this.resetDialogState();
  }

  private resetDialogState(): void {
    this.errorMessage.set(null);
    this.attempted.set(false);
    this.keyNameConflictError.set(null);
    this.allowedIpsTouched.set(false);
    this.formChanges.mark();
    this.showDialog.set(true);
  }

  createCacheInsteadOfPick(): void {
    this.createForKey = true;
    this.showDialog.set(false);
    this.showCreateCache.set(true);
  }

  cacheCreatedForKey(cache: string): void {
    this.createForKey = false;
    this.formCaches.update((current) => ({ ...current, mode: 'specific', targets: [...current.targets, { name: cache, permissions: cacheDefaults }] }));
    this.cacheCreated.emit(cache);
    this.showDialog.set(true);
  }

  createCacheClosed(visible: boolean): void {
    if (visible || !this.createForKey) return;
    this.createForKey = false;
    this.showDialog.set(true);
  }

  invalidIps(): string[] {
    return splitLines(this.formAllowedIps).filter((entry) => !isIpNetwork(entry));
  }

  allowedIpsError(): string | null {
    const invalid = this.allowedIpsTouched() || this.attempted() ? this.invalidIps() : [];
    return invalid.length > 0 ? 'Not an IP address or CIDR: ' + invalid.join(', ') : null;
  }

  private grantable(options: readonly PermissionTargetOption[] | null, row: TargetPermissions): string[] {
    const allowed = options?.find((option) => option.name === row.name)?.grantablePermissionIds;
    return allowed ? row.permissions.filter((id) => allowed.includes(id)) : row.permissions;
  }

  private buildAccessFields(): AccessFields {
    const serverWide = this.serverWideIds();
    const projects = this.projects() ? this.formProjects() : noTargets;
    const caches = this.caches() ? this.formCaches() : noTargets;
    const server = this.isSpecificModeSelected() ? [] : Object.keys(this.formServerPermissions).filter((id) => this.formServerPermissions[id] && serverWide.has(id));
    return {
      permissions: [...projects.all.filter((id) => !serverWide.has(id)), ...server],
      cache_permissions: [...caches.all],
      projects: projects.targets.map((row) => ({ project: row.name, permissions: this.grantable(this.projects(), row) })),
      caches: caches.targets.map((row) => ({ cache: row.name, permissions: this.grantable(this.caches(), row) })),
    };
  }

  nameError(): string | null {
    const conflict = this.keyNameConflictError();
    if (conflict && conflict.name === this.formName.trim()) return conflict.message;
    return this.attempted() && !this.formName.trim() ? 'Enter a name.' : null;
  }

  expiryError(): string | null {
    return this.editingKey() ? null : fieldChecks.positiveInteger(this.formExpiresInDays);
  }

  projectsError(): string | null {
    const empty = this.formProjects().mode === 'specific' && this.formProjects().targets.length === 0;
    return this.attempted() && this.projects() && empty ? 'Add at least one project.' : null;
  }

  cachesError(): string | null {
    const empty = this.formCaches().mode === 'specific' && this.formCaches().targets.length === 0;
    return this.attempted() && this.caches() && empty ? 'Add at least one cache.' : null;
  }

  permissionsError(): string | null {
    const fields = this.buildAccessFields();
    const rows = [...fields.projects, ...fields.caches];
    const nothingSelected = !fields.permissions.length && !fields.cache_permissions.length && rows.every((row) => !row.permissions.length);
    return this.attempted() && nothingSelected ? 'Select at least one permission.' : null;
  }

  saveKey(): void {
    if (this.creating() || this.saving()) return;
    this.attempted.set(true);
    if (this.nameError() || this.expiryError() || this.projectsError() || this.cachesError() || this.permissionsError() || this.allowedIpsError()) {
      this.revealFirstInvalid(() => this.keyForm()?.nativeElement);
      return;
    }
    const name = this.formName.trim();
    const access = this.buildAccessFields();
    const allowedIps = splitLines(this.formAllowedIps);
    const editing = this.editingKey();
    this.errorMessage.set(null);
    if (editing) {
      const patch = keyChanges(editing, name, access, allowedIps);
      if (Object.keys(patch).length === 0) {
        this.showDialog.set(false);
        return;
      }
      this.saving.set(true);
      this.requests()
        .update(editing.id, patch)
        .subscribe({
          next: () => {
            this.saving.set(false);
            this.showDialog.set(false);
            this.notify.success('API key saved');
            this.loadKeys();
          },
          error: (err: unknown) => {
            this.showApiKeyNameConflictOrErrorMessage(err, name, 'Failed to save key.');
            this.saving.set(false);
          },
        });
      return;
    }
    const body: CreateApiKeyRequest = { name, ...access, allowed_ips: allowedIps };
    if (this.formExpiresInDays !== null) body.expires_in_days = this.formExpiresInDays;
    this.creating.set(true);
    this.requests()
      .create(body)
      .subscribe({
        next: (keyValue) => {
          this.creating.set(false);
          this.showDialog.set(false);
          this.showNewKey(keyValue, !access.cache_permissions.length && access.caches.length === 1 ? access.caches[0].cache : null);
          this.loadKeys();
        },
        error: (err: unknown) => {
          this.showApiKeyNameConflictOrErrorMessage(err, name, 'Failed to create key.');
          this.creating.set(false);
        },
      });
  }

  private showNewKey(keyValue: string, cache: string | null): void {
    this.createdKeyValue.set(keyValue);
    this.cacheClientSetupTexts.set(null);
    if (cache) this.fetchCacheSigningKeyAndSetApiKeyUsageInstructions(cache, keyValue);
    this.showKeyDialog.set(true);
  }

  private fetchCacheSigningKeyAndSetApiKeyUsageInstructions(cache: string, keyValue: string): void {
    const serverUrl = this.config.serveUrl;
    this.cachesService
      .getCache(cache)
      .pipe(catchError(() => of(null)))
      .subscribe((response) => {
        this.cacheClientSetupTexts.set({
          netrcCredentialsLine: buildNetrcEntryForServerUrl(serverUrl, keyValue),
          nixConfExtraSubstitutersAndTrustedPublicKeysLines: buildNixConfCacheSubstituterAndKeyLines(
            `${serverUrl}/cache/${cache}`,
            response?.public_key ? [response.public_key] : [],
          ),
          installNetrcCommand: buildGradientCliInstallNetrcCommand(serverUrl, cache, keyValue),
        });
      });
  }

  private showApiKeyNameConflictOrErrorMessage(err: unknown, name: string, fallback: string): void {
    if (err instanceof ApiError && err.code === 'already_exists') {
      this.keyNameConflictError.set({ name, message: err.message });
      this.revealFirstInvalid(() => this.keyForm()?.nativeElement);
      return;
    }
    this.errorMessage.set(apiErrorMessage(err, fallback));
  }

  openApiKeyAccessDialog(key: ApiKeyInfo): void {
    this.apiKeyWithOpenReachDialog.set(key);
    this.apiKeyVisibleProjectsAndCachesWithPermissionsResponse.set(null);
    this.apiKeyReachLoadError.set(null);
    this.isApiKeyAccessDialogVisible.set(true);
    this.requests()
      .reach?.(key)
      .subscribe({
        next: (reach) => this.apiKeyVisibleProjectsAndCachesWithPermissionsResponse.set(reach),
        error: (error: unknown) => this.apiKeyReachLoadError.set(error),
      });
  }

  buildCurlCommandExampleForKeyScope(key: ApiKeyInfo): string {
    const onlyProject = !key.permissions.length && key.projects.length === 1 ? key.projects[0].project : null;
    const onlyCache = !key.permissions.length && !key.projects.length && !key.cache_permissions.length && key.caches.length === 1 ? key.caches[0].cache : null;
    const path = onlyProject ? `projects/${onlyProject}` : onlyCache ? `caches/${onlyCache}` : 'projects';
    return `curl -H "Authorization: Bearer $GRADIENT_TOKEN" ${this.config.apiBaseUrl}/${path}`;
  }

  describePermissions(key: ApiKeyInfo, maxResources = Infinity): string {
    const ids = new Set([
      ...key.permissions,
      ...key.cache_permissions,
      ...projectRows(key.projects).flatMap((row) => this.grantable(this.projects(), row)),
      ...cacheRows(key.caches).flatMap((row) => row.permissions),
    ]);
    return summarizePermissions([...ids], maxResources);
  }

  private accessBadges(key: ApiKeyInfo): AccessBadge[] {
    const serverWide = this.serverWideIds();
    const labels = (options: readonly PermissionTargetOption[] | null, names: string[]) =>
      names.map((name) => options?.find((option) => option.name === name)?.label ?? name);
    const badge = (label: string, all: string[], names: string[]): AccessBadge | null => {
      const text = getTargetBadgeText(label, all, names);
      return text ? { text, title: getTargetBadgeText(label, all, names, Infinity)! } : null;
    };
    const badges = [
      badge('Projects', key.permissions.filter((id) => !serverWide.has(id)), labels(this.projects(), key.projects.map((row) => row.project))),
      badge('Caches', key.cache_permissions, labels(this.caches(), key.caches.map((row) => row.cache))),
    ].filter((entry): entry is AccessBadge => entry !== null);
    if (badges.length) return badges;
    const text = key.permissions.length ? 'Whole Server' : 'No Access';
    return [{ text, title: text }];
  }

  regenerateApiKey(key: ApiKeyInfo): void {
    this.confirm
      .confirm({
        title: 'Regenerate API key',
        target: key.name,
        consequence:
          'Do you really want to regenerate the API Token? The current token is invalid right away. Scripts and pipelines that use that token have no access until they get a new token.',
        confirmLabel: 'Regenerate',
        failure: 'Regenerating the API key failed.',
        severity: 'danger',
        action: () => this.requests().regenerate(key.id),
      })
      .subscribe((keyValue) => {
        this.notify.success('API key regenerated');
        this.showNewKey(keyValue, !key.cache_permissions.length && key.caches.length === 1 ? key.caches[0].cache : null);
        this.loadKeys();
      });
  }

  revokeKey(key: ApiKeyInfo): void {
    this.confirm
      .confirm({
        title: 'Revoke API key',
        target: key.name,
        consequence: 'The key is invalid right away. Scripts and pipelines that use this key lose access.',
        confirmLabel: 'Revoke',
        failure: 'Revoking the API key failed.',
        severity: 'danger',
        action: () => this.requests().revoke(key.id),
      })
      .subscribe(() => {
        this.notify.success('API key revoked');
        this.loadKeys();
      });
  }

  deleteKey(key: ApiKeyInfo): void {
    this.confirm
      .confirm({
        title: 'Delete API key',
        target: key.name,
        consequence: 'It will stop working immediately. Scripts and pipelines that use this key lose access.',
        confirmLabel: 'Delete',
        failure: 'Deleting the API key failed.',
        action: () => this.requests().delete(key),
      })
      .subscribe(() => {
        this.notify.success('API key deleted');
        const index = this.keys().findIndex((listed) => listed.id === key.id);
        this.keys.update((keys) => keys.filter((listed) => listed.id !== key.id));
        afterNextRender(() => this.focusNextApiKeyRowOrHeadingAfterDelete(index), { injector: this.injector });
      });
  }

  private focusNextApiKeyRowOrHeadingAfterDelete(index: number): void {
    const row = this.host.nativeElement.querySelectorAll('gr-row')[index];
    const target = row?.querySelector<HTMLElement>('button:not(:disabled)') ?? this.host.nativeElement.ownerDocument.querySelector<HTMLElement>('h1');
    target?.focus();
  }

  private rowActionMenuFor(key: ApiKeyInfo): MenuItem[] {
    if (key.managed || key.revoked_at || this.isApiKeyExpired(key)) return [];
    return [
      { label: 'Regenerate', icon: 'refresh', command: () => this.regenerateApiKey(key) },
      { label: 'Revoke', icon: 'block', danger: true, command: () => this.revokeKey(key) },
      { separator: true },
      { label: 'Delete', icon: 'delete', danger: true, command: () => this.deleteKey(key) },
    ];
  }

  isApiKeyExpired(key: ApiKeyInfo): boolean {
    return !!key.expires_at && serverTime(key.expires_at).getTime() <= Date.now();
  }
}
