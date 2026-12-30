/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, computed, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute } from '@angular/router';
import { Observable, map, of, switchMap } from 'rxjs';
import type { CanComponentDeactivate } from '@core/guards/unsaved-changes.guard';
import type { ProductRequest, ProductResponse } from '@core/models';
import { accessTo } from '@core/models/access.model';
import { injectTaskAccessData } from '@core/resolvers/inject-access';
import { ApiError, apiErrorMessage } from '@core/services/api.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import {
  ButtonComponent,
  CheckboxComponent,
  CopyFieldComponent,
  FormFieldComponent,
  InputDirective,
  LoadStateComponent,
  MessageBannerComponent,
  PageLayoutComponent,
  SettingsSectionComponent,
} from '@gradient/ui/ui';
import { AccessService, ManagedDisableDirective, SettingsAccessStateBadgeComponent } from '@shared/access';
import { ConfirmService } from '@shared/confirm';
import { mergeServerFieldsKeepingEdits, splitList, unsavedChanges } from '@shared/forms';
import { links } from '@shared/routing';
import { NoTagTriggerWarningComponent } from '../no-tag-trigger-warning.component';
import { type ChecklistPackage, SearchablePackageChecklistComponent } from '../searchable-package-checklist.component';
import { buildTaskTriggerAccess, injectTagBuilds } from '../tag-builds';

interface ProductForm {
  name: string;
  packages: string[];
  tagPatterns: string;
  nextReleaseBranch: string;
  publishOnlyWhenComplete: boolean;
  attachToGitHostRelease: boolean;
  publicPage: boolean;
}

function readForm(product: ProductResponse): ProductForm {
  return {
    name: product.name,
    packages: [...product.packages],
    tagPatterns: product.tag_patterns.join(', '),
    nextReleaseBranch: product.next_release_branch ?? '',
    publishOnlyWhenComplete: product.publish_only_when_complete,
    attachToGitHostRelease: product.attach_to_git_host_release,
    publicPage: product.public_page,
  };
}

function toProductRequest(form: ProductForm): ProductRequest {
  return {
    name: form.name.trim(),
    packages: form.packages,
    tag_patterns: splitList(form.tagPatterns),
    next_release_branch: form.nextReleaseBranch.trim() || null,
    publish_only_when_complete: form.publishOnlyWhenComplete,
    attach_to_git_host_release: form.attachToGitHostRelease,
    public_page: form.publicPage,
  };
}

function selectablePackageNames(newest: readonly string[] | null, product: ProductResponse): ChecklistPackage[] {
  if (!newest) return product.packages.map((name) => ({ name }));
  const missing = product.packages.filter((name) => !newest.includes(name));
  return [...newest.map((name) => ({ name })), ...missing.map((name) => ({ name, note: 'Not in the newest build' }))];
}

@Component({
  selector: 'app-product-settings',
  standalone: true,
  imports: [
    FormsModule,
    ButtonComponent,
    CheckboxComponent,
    CopyFieldComponent,
    FormFieldComponent,
    InputDirective,
    LoadStateComponent,
    MessageBannerComponent,
    PageLayoutComponent,
    SettingsSectionComponent,
    ManagedDisableDirective,
    SettingsAccessStateBadgeComponent,
    NoTagTriggerWarningComponent,
    SearchablePackageChecklistComponent,
  ],
  templateUrl: './product-settings.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ProductSettingsComponent implements OnInit, CanComponentDeactivate {
  private route = inject(ActivatedRoute);
  private sbom = inject(SbomApiService);
  private crumbs = inject(BreadcrumbsService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  private accessService = inject(AccessService);
  private accessData = injectTaskAccessData();

  protected readonly project = this.route.snapshot.paramMap.get('project') ?? '';
  protected readonly task = this.route.snapshot.paramMap.get('task') ?? '';
  private readonly productId = this.route.snapshot.paramMap.get('product') ?? '';

  protected product = signal<ProductResponse | null>(null);
  protected loadError = signal<unknown>(null);
  protected form = signal<ProductForm | null>(null);
  protected saving = signal(false);
  protected error = signal<string | null>(null);
  private newestPackages = signal<string[] | null>(null);
  protected packagesError = signal<unknown>(null);

  protected breadcrumb = computed(() => this.crumbs.task(
    this.project,
    this.task,
    { label: 'Releases', link: links.releases(this.project, this.task) },
    { label: `${this.product()?.name ?? 'Product'} settings` },
  ));
  private permissions = computed(() => this.accessData()?.task.permissions ?? []);
  protected access = computed(() => {
    const product = this.product();
    return product && accessTo({ managed: product.managed, permissions: this.permissions() }, 'editProducts');
  });
  protected isWritable = computed(() => {
    const access = this.access();
    return !!access && this.accessService.isWritable(access);
  });
  protected triggerAccess = computed(() => buildTaskTriggerAccess(this.accessData()?.task));
  protected packages = computed(() => {
    const product = this.product();
    return product ? selectablePackageNames(this.newestPackages(), product) : [];
  });
  protected tagPatterns = computed(() => splitList(this.form()?.tagPatterns ?? ''));
  protected tagBuilds = injectTagBuilds(() =>
    this.product() && this.permissions().includes('editProducts') ? { project: this.project, task: this.task, patterns: this.tagPatterns() } : null);
  protected nameError = computed(() => (this.form()?.name.trim() ? null : 'Enter a name.'));
  protected packagesMissing = computed(() => !this.form()?.packages.length);

  readonly unsaved = unsavedChanges(() => this.form(), 'Product settings');

  ngOnInit(): void {
    this.load();
    this.loadNewestPackages();
  }

  canDeactivate(): boolean | Observable<boolean> {
    return this.unsaved.canLeave();
  }

  protected load(): void {
    this.loadError.set(null);
    this.sbom.getTaskProducts(this.project, this.task).subscribe({
      next: ({ products }) => {
        const product = products.find(({ id }) => id === this.productId);
        if (product) this.showSaved(product);
        else this.loadError.set(new ApiError('This product does not exist.', 404));
      },
      error: (error: unknown) => this.loadError.set(error),
    });
  }

  protected loadNewestPackages(): void {
    this.packagesError.set(null);
    this.sbom.listFinishedReleaseReadyEvaluations(this.project, this.task).pipe(
      switchMap(([newest]) => (newest ? this.sbom.loadAllEntryPoints(this.project, this.task, newest.id) : of([]))),
      map((entryPoints) => entryPoints.map((entryPoint) => entryPoint.eval)),
    ).subscribe({
      next: (names) => this.newestPackages.set(names.length ? names : null),
      error: (error: unknown) => this.packagesError.set(error),
    });
  }

  protected change(fields: Partial<ProductForm>): void {
    this.form.update((form) => form && { ...form, ...fields });
  }

  protected save(): void {
    const product = this.product();
    const form = this.form();
    if (!product || !form || this.saving() || this.nameError() || this.packagesMissing() || !this.unsaved.changed()) return;
    const saved = toProductRequest(readForm(product));
    const changes: ProductRequest = Object.fromEntries(
      Object.entries(toProductRequest(form)).filter(([key, value]) => JSON.stringify(value) !== JSON.stringify(saved[key as keyof ProductRequest])),
    );
    this.error.set(null);
    const updateProduct = () => this.sbom.updateProduct(this.project, this.task, product.id, changes);
    if (changes.next_release_branch === null) {
      this.confirm.confirm({
        title: 'Remove the branch',
        target: `Next release of ${product.name}`,
        consequence: 'The next release is deleted. The answers of the project stay.',
        confirmLabel: 'Save Changes',
        failure: 'Failed to save the product settings.',
        action: updateProduct,
      }).subscribe((answer) => this.showSavedKeepingEdits(answer, form));
      return;
    }
    this.saving.set(true);
    updateProduct().subscribe({
      next: (answer) => {
        this.saving.set(false);
        this.showSavedKeepingEdits(answer, form);
      },
      error: (error: unknown) => {
        this.saving.set(false);
        this.error.set(apiErrorMessage(error, 'Failed to save the product settings.'));
      },
    });
  }

  private showSaved(product: ProductResponse): void {
    this.product.set(product);
    this.form.set(readForm(product));
    this.unsaved.mark();
  }

  private showSavedKeepingEdits(product: ProductResponse, formAtRequest: ProductForm): void {
    const currentForm = this.form() ?? formAtRequest;
    this.showSaved(product);
    this.form.set(mergeServerFieldsKeepingEdits(formAtRequest, currentForm, readForm(product)));
    this.notify.success('Product settings saved');
  }
}
