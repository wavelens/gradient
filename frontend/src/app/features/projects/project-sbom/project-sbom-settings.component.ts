/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, computed, inject, signal, viewChild } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute } from '@angular/router';
import { Observable, forkJoin, of } from 'rxjs';
import type { CanComponentDeactivate } from '@core/guards/unsaved-changes.guard';
import type { CacheSubscriptionItem, LockFileParser, ManufacturerRequest, ManufacturerResponse, Permission, ProjectFilePattern, ProjectLicense } from '@core/models';
import { accessTo } from '@core/models/access.model';
import { injectProject } from '@core/resolvers/project-access.resolver';
import { apiErrorMessage } from '@core/services/api.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NotifyService } from '@core/services/notify.service';
import { ProjectsService } from '@core/services/projects.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import {
  ButtonComponent, FormFieldComponent, InputDirective, LoadStateComponent, MessageBannerComponent, PageLayoutComponent, SelectComponent, SettingsSectionComponent,
} from '@gradient/ui/ui';
import {
  AccessService, ManagedDisableDirective, ServerConfigurationManagedLockButtonComponent, SettingsAccessStateBadgeComponent, requestIfProjectMember,
} from '@shared/access';
import { mergeServerFieldsKeepingEdits, unsavedChanges } from '@shared/forms';
import { isEmailOrWebAddress } from '@shared/forms/validators';
import { ProjectSettingsNavigationComponent } from '../project-settings-navigation/project-settings-navigation.component';
import { FilePatternSection } from './file-pattern-section.component';
import { LockFileReadersSection } from './lock-file-readers-section.component';
import { ProjectLicensesSection } from './project-licenses-section.component';

const privateKeyErrorText = 'This is a private key. Paste the public key.';

interface ProjectSbomForm {
  company: string;
  contact: string;
  securityContact: string;
  reportEncryptionKey: string;
  signingCache: string;
}

function readForm(manufacturer: ManufacturerResponse): ProjectSbomForm {
  return {
    company: manufacturer.name ?? '',
    contact: manufacturer.contact ?? '',
    securityContact: manufacturer.security_contact ?? '',
    reportEncryptionKey: manufacturer.report_encryption_key ?? '',
    signingCache: manufacturer.signing_cache ?? '',
  };
}

function toManufacturerRequest(form: ProjectSbomForm): ManufacturerRequest {
  return {
    name: form.company.trim() || null,
    contact: form.contact.trim() || null,
    security_contact: form.securityContact.trim() || null,
    report_encryption_key: form.reportEncryptionKey.trim() || null,
    signing_cache: form.signingCache || null,
  };
}

function getContactError(contact: string | undefined): string | null {
  const isValid = !contact?.trim() || isEmailOrWebAddress(contact.trim());
  return isValid ? null : 'Enter an email address or a website address such as https://example.com';
}

function containsPgpPrivateKey(text: string): boolean {
  return text.includes('PRIVATE KEY');
}

@Component({
  selector: 'app-project-sbom-settings',
  imports: [
    FormsModule,
    ButtonComponent,
    FormFieldComponent,
    InputDirective,
    LoadStateComponent,
    MessageBannerComponent,
    PageLayoutComponent,
    SelectComponent,
    SettingsSectionComponent,
    ManagedDisableDirective,
    ServerConfigurationManagedLockButtonComponent,
    SettingsAccessStateBadgeComponent,
    ProjectSettingsNavigationComponent,
    FilePatternSection,
    LockFileReadersSection,
    ProjectLicensesSection,
  ],
  templateUrl: './project-sbom-settings.component.html',
  styles: 'gr-settings-section ~ * { display: block; margin-bottom: 24px; }',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ProjectSbomSettingsComponent implements OnInit, CanComponentDeactivate {
  private sbom = inject(SbomApiService);
  private projects = inject(ProjectsService);
  private crumbs = inject(BreadcrumbsService);
  private notify = inject(NotifyService);
  private accessService = inject(AccessService);
  private resolvedProject = injectProject();

  protected readonly project = inject(ActivatedRoute).snapshot.paramMap.get('project') ?? '';
  protected breadcrumb = computed(() => this.crumbs.projectSettings(this.project));

  protected loadError = signal<unknown>(null);
  protected manufacturer = signal<ManufacturerResponse | null>(null);
  protected form = signal<ProjectSbomForm | null>(null);
  protected licenses = signal<ProjectLicense[]>([]);
  protected readers = signal<LockFileParser[]>([]);
  protected filePatterns = signal<ProjectFilePattern[]>([]);
  private caches = signal<CacheSubscriptionItem[]>([]);
  protected saving = signal(false);
  protected error = signal<string | null>(null);

  protected productsAccess = computed(() => this.accessWith('editProducts', false));
  protected companyAccess = computed(() => this.accessWith('editProducts', this.manufacturer()?.managed));
  protected signingCacheAccess = computed(() => this.accessWith('manageProjectSettings', this.manufacturer()?.managed));
  protected pageAccess = computed(() => (this.signingCacheAccess().canEdit ? { ...this.signingCacheAccess(), managed: false } : this.productsAccess()));
  protected canSave = computed(() => this.accessService.isWritable(this.companyAccess()) || this.accessService.isWritable(this.signingCacheAccess()));

  protected signingCacheOptions = computed(() => {
    const saved = this.manufacturer()?.signing_cache;
    const caches = this.caches().filter(({ name, mode, status }) => name === saved || (status === 'active' && mode !== 'ReadOnly'));
    const missing = saved && !caches.some(({ name }) => name === saved) ? [{ label: saved, value: saved }] : [];
    return [{ label: 'Not signed', value: '' }, ...caches.map(({ name, display_name }) => ({ label: display_name || name, value: name })), ...missing];
  });
  protected signingCacheHint = computed(() =>
    `The key of this cache signs published SBOMs.${this.signingCacheAccess().canEdit ? '' : ' Only the admins of this project can change it.'}`);
  protected contactError = computed(() => getContactError(this.form()?.contact));
  protected securityContactError = computed(() => getContactError(this.form()?.securityContact));
  private privateKeyRejected = signal(false);
  private typedPrivateKeyError = computed(() => (containsPgpPrivateKey(this.form()?.reportEncryptionKey ?? '') ? privateKeyErrorText : null));
  protected pgpPublicKeyError = computed(() => (this.privateKeyRejected() ? privateKeyErrorText : this.typedPrivateKeyError()));
  protected fieldError = computed(() => this.contactError() ?? this.securityContactError() ?? this.typedPrivateKeyError());

  private licensesSection = viewChild(ProjectLicensesSection);
  private lockFileReadersSection = viewChild(LockFileReadersSection);
  private filePatternSection = viewChild(FilePatternSection);

  readonly unsaved = unsavedChanges(() => this.form(), 'SBOM settings', () =>
    [this.licensesSection(), this.lockFileReadersSection(), this.filePatternSection()].some((section) => section?.hasUnsavedChanges()));

  ngOnInit(): void {
    this.load();
  }

  canDeactivate(): boolean | Observable<boolean> {
    return this.unsaved.canLeave();
  }

  protected load(): void {
    this.loadError.set(null);
    requestIfProjectMember(this.resolvedProject(), () => forkJoin({
      manufacturer: this.sbom.getManufacturer(this.project),
      licenses: this.sbom.getCustomLicenses(this.project),
      readers: this.sbom.getLockFileParsers(this.project),
      filePatterns: this.sbom.getProjectFilePatterns(this.project),
      caches: this.signingCacheAccess().canEdit ? this.projects.getSubscribedCaches(this.project) : of([]),
    })).subscribe({
      next: ({ manufacturer, licenses, readers, filePatterns, caches }) => {
        this.licenses.set(licenses);
        this.readers.set(readers);
        this.filePatterns.set(filePatterns);
        this.caches.set(caches);
        this.showSaved(manufacturer);
      },
      error: (error: unknown) => this.loadError.set(error),
    });
  }

  protected change(fields: Partial<ProjectSbomForm>): void {
    this.form.update((form) => form && { ...form, ...fields });
  }

  protected preventPrivateKeyInput(event: InputEvent): void {
    if (!containsPgpPrivateKey(event.data ?? event.dataTransfer?.getData('text/plain') ?? '')) return;
    event.preventDefault();
    this.privateKeyRejected.set(true);
  }

  protected onPgpPublicKeyChange(reportEncryptionKey: string): void {
    this.privateKeyRejected.set(false);
    this.change({ reportEncryptionKey });
  }

  protected save(): void {
    const form = this.form();
    const manufacturer = this.manufacturer();
    if (!form || !manufacturer || this.saving() || this.fieldError() || !this.unsaved.changed()) return;
    const saved = toManufacturerRequest(readForm(manufacturer));
    const changes: ManufacturerRequest = Object.fromEntries(
      Object.entries(toManufacturerRequest(form)).filter(([key, value]) => value !== saved[key as keyof ManufacturerRequest]),
    );
    this.error.set(null);
    this.privateKeyRejected.set(false);
    this.saving.set(true);
    this.sbom.saveManufacturer(this.project, changes).subscribe({
      next: (answer) => {
        this.saving.set(false);
        this.showSavedKeepingEdits(answer, form);
        this.notify.success('SBOM settings saved');
      },
      error: (error: unknown) => {
        this.saving.set(false);
        this.restoreSavedPublicKey();
        this.error.set(apiErrorMessage(error, 'Failed to save the SBOM settings.'));
      },
    });
  }

  protected showCompanySavedWithLicense(manufacturer: ManufacturerResponse): void {
    this.showSavedKeepingEdits(manufacturer, readForm(this.manufacturer() ?? manufacturer));
  }

  private restoreSavedPublicKey(): void {
    const manufacturer = this.manufacturer();
    if (manufacturer) this.change({ reportEncryptionKey: readForm(manufacturer).reportEncryptionKey });
  }

  private accessWith(permission: Permission, managed = false) {
    return accessTo({ managed, permissions: this.resolvedProject()?.permissions ?? [] }, permission);
  }

  private showSaved(manufacturer: ManufacturerResponse): void {
    this.manufacturer.set(manufacturer);
    this.form.set(readForm(manufacturer));
    this.unsaved.mark();
  }

  private showSavedKeepingEdits(manufacturer: ManufacturerResponse, formAtRequest: ProjectSbomForm): void {
    const currentForm = this.form() ?? formAtRequest;
    this.showSaved(manufacturer);
    this.form.set(mergeServerFieldsKeepingEdits(formAtRequest, currentForm, readForm(manufacturer)));
  }
}
