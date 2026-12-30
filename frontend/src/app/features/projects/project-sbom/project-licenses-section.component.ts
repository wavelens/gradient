/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, ElementRef, Injector, booleanAttribute, computed, inject, input, model, output, signal } from '@angular/core';
import { Observable, map, of, switchMap, tap } from 'rxjs';
import type { ChangeCustomLicenseRequest, ManufacturerResponse, ProjectLicense } from '@core/models';
import { apiErrorMessage } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { BorderedRowListComponent, ButtonComponent, DialogComponent, FormFieldComponent, MessageBannerComponent } from '@gradient/ui/ui';
import { ConfirmService } from '@shared/confirm';
import { FileChooserComponent, OwnLicenseForm, buildLicenseReference, dialogFormChangesSinceOpen } from '@shared/forms';
import { moveFocusAfterDelete } from '@shared/ui';
import { ProjectSbomRowComponent } from './project-sbom-row.component';

const maxLicenseTextLength = 200_000;
const maxBytesPerCharacter = 4;
const textTooLong = 'The license text can have at most 200,000 characters.';

async function loadLicenseTextFile(file: File): Promise<string> {
  const fileTooLong = `${file.name} has more than 200,000 characters.`;
  if (file.size > maxLicenseTextLength * maxBytesPerCharacter) throw new Error(fileTooLong);
  const text = await file.arrayBuffer().then((bytes) => new TextDecoder('utf-8', { fatal: true }).decode(bytes)).catch(() => '\0');
  if (text.includes('\0')) throw new Error(`${file.name} is not a text file.`);
  if ([...text].length > maxLicenseTextLength) throw new Error(fileTooLong);
  return text;
}

@Component({
  selector: 'app-project-licenses-section',
  imports: [
    BorderedRowListComponent, ButtonComponent, DialogComponent, FileChooserComponent, FormFieldComponent, MessageBannerComponent, OwnLicenseForm,
    ProjectSbomRowComponent,
  ],
  templateUrl: './project-licenses-section.component.html',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ProjectLicensesSection {
  private sbom = inject(SbomApiService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  private injector = inject(Injector);
  private host = inject<ElementRef<HTMLElement>>(ElementRef);

  readonly project = input.required<string>();
  readonly canEdit = input(false, { transform: booleanAttribute });
  readonly licenses = model.required<ProjectLicense[]>();
  readonly savedCompany = input('');
  readonly typedCompany = input('');
  readonly companySetByConfig = input(false, { transform: booleanAttribute });
  readonly companySaved = output<ManufacturerResponse>();

  protected dialogOpen = signal(false);
  protected shownLicense = signal<ProjectLicense | null>(null);
  protected name = signal('');
  protected text = signal('');
  protected company = signal('');
  protected file = signal<File | null>(null);
  protected fileError = signal<string | null>(null);
  protected saving = signal(false);
  protected error = signal<string | null>(null);

  protected cannotAddLicenseUntilAdminSetsCompanyName = computed(() => !this.shownLicense() && !this.savedCompany() && this.companySetByConfig());
  protected readOnly = computed(() => !this.canEdit() || !!this.shownLicense()?.managed || this.cannotAddLicenseUntilAdminSetsCompanyName());
  protected header = computed(() => (!this.shownLicense() ? 'Add license' : this.readOnly() ? 'License' : 'Edit license'));
  protected textError = computed(() => ([...this.text()].length > maxLicenseTextLength ? textTooLong : null));
  protected saveError = computed(() => {
    if (!this.shownLicense() && !this.savedCompany() && !this.company().trim()) return 'Enter the name of your company';
    if (!this.name().trim()) return 'Enter a name for the license';
    return this.text().trim() ? this.textError() : 'Paste the text of the license';
  });
  protected readonly changes = dialogFormChangesSinceOpen(() => [this.name(), this.text(), this.company()]);

  hasUnsavedChanges(): boolean {
    return this.dialogOpen() && this.changes.changed();
  }

  protected open(license: ProjectLicense | null): void {
    this.shownLicense.set(license);
    this.name.set(license?.name ?? '');
    this.text.set(license?.text ?? '');
    this.company.set(this.typedCompany().trim());
    this.file.set(null);
    this.fileError.set(null);
    this.error.set(null);
    this.changes.mark();
    this.dialogOpen.set(true);
  }

  protected changeText(text: string): void {
    if (this.fileError()) this.file.set(null);
    this.fileError.set(null);
    this.text.set(text);
  }

  protected async readTextFile(file: File | null): Promise<void> {
    this.file.set(file);
    this.fileError.set(null);
    if (!file) return;
    try {
      const text = await loadLicenseTextFile(file);
      if (this.file() === file) this.changeText(text);
    } catch (error) {
      if (this.file() === file) this.fileError.set((error as Error).message);
    }
  }

  protected save(): void {
    if (this.saving() || this.saveError()) return;
    const license = this.shownLicense();
    this.error.set(null);
    this.saving.set(true);
    (license ? this.updateLicense(license) : this.createLicense()).subscribe({
      next: (saved) => {
        this.licenses.update((licenses) => [...licenses.filter(({ id }) => id !== saved.id), saved].sort((a, b) => a.name.localeCompare(b.name)));
        this.saving.set(false);
        this.dialogOpen.set(false);
        this.notify.success('License saved');
      },
      error: (error: unknown) => {
        this.saving.set(false);
        this.error.set(apiErrorMessage(error, 'Failed to save the license.'));
      },
    });
  }

  protected delete(license: ProjectLicense): void {
    this.confirm.confirm({
      title: 'Delete license',
      target: license.name,
      consequence: 'New SBOMs can no longer use this license.',
      confirmLabel: 'Delete',
      failure: 'Failed to delete the license.',
      action: () => this.sbom.deleteCustomLicense(this.project(), license.id),
    }).subscribe(() => {
      const index = this.licenses().indexOf(license);
      this.licenses.update((licenses) => licenses.filter(({ id }) => id !== license.id));
      this.notify.success('License deleted');
      moveFocusAfterDelete(this.host.nativeElement, index, this.injector);
    });
  }

  private updateLicense(license: ProjectLicense): Observable<ProjectLicense> {
    const name = this.name().trim();
    const text = this.text();
    const changes: ChangeCustomLicenseRequest = { ...(name !== license.name && { name }), ...(text !== license.text && { text }) };
    return Object.keys(changes).length ? this.sbom.updateCustomLicense(this.project(), license.id, changes) : of(license);
  }

  private createLicense(): Observable<ProjectLicense> {
    const company = this.savedCompany() || this.company().trim();
    const name = this.name().trim();
    const saveCompany: Observable<unknown> = this.savedCompany()
      ? of(null)
      : this.sbom.saveManufacturer(this.project(), { name: company }).pipe(tap((saved) => this.companySaved.emit(saved)));
    return saveCompany.pipe(
      map(() => ({ license_ref: buildLicenseReference(company, name), name, text: this.text() })),
      switchMap((license) => this.sbom.createCustomLicense(this.project(), license)),
    );
  }
}
