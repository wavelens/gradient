/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, effect, inject, model, signal, untracked, viewChild } from '@angular/core';
import { takeUntilDestroyed, toObservable } from '@angular/core/rxjs-interop';
import { FormsModule } from '@angular/forms';
import { Router, RouterLink } from '@angular/router';
import { catchError, forkJoin, map, of, startWith, switchMap } from 'rxjs';
import type { EntryPointSummary, ProductResponse, ReleaseRequest } from '@core/models';
import { ApiError, apiErrorMessage } from '@core/services/api.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { TasksService } from '@core/services/tasks.service';
import {
  ButtonComponent,
  CheckboxComponent,
  DialogComponent,
  FormFieldComponent,
  InputDirective,
  LoadStateComponent,
  SelectComponent,
  SubmitDirective,
} from '@gradient/ui/ui';
import { type CreateReleaseInput, createDownloadBuildSbom } from '@shared/evaluation';
import { splitList } from '@shared/forms';
import { invalidReleaseVersionText, isValidReleaseVersion, suggestVersionFromRef } from '@shared/releases';
import { links } from '@shared/routing';
import { packageNameFromDerivationPath } from '@shared/text';
import { getEntryPointShortName } from '@features/tasks/task-detail/entry-point-groups';
import { NoTagTriggerWarningComponent } from '../no-tag-trigger-warning.component';
import { ReleaseBuildPickerComponent } from '../release-build-picker/release-build-picker.component';
import { type TaskTriggerAccess, injectTagBuilds, buildTaskTriggerAccess } from '../tag-builds';
import { type ExistingRelease, VersionExistsErrorComponent } from '../version-exists-error.component';

const newProduct = 'new';
const defaultTagPatterns = 'v*, !*-rc*';

interface TaskProducts {
  products?: ProductResponse[];
  access?: TaskTriggerAccess;
  error?: unknown;
}

function suggestProductName({ eval: attribute, derivation_path: derivationPath, version }: EntryPointSummary, task: string): string {
  const packageName = packageNameFromDerivationPath(derivationPath);
  const names = [
    getEntryPointShortName(attribute).split('.').at(-1),
    version && packageName.endsWith(`-${version}`) ? packageName.slice(0, -version.length - 1) : packageName.replace(/-\d+(\.\d.*|(-\d+)*)$/, ''),
  ];
  return names.find((name) => name && name !== 'default') ?? task;
}

@Component({
  selector: 'app-create-release-dialog',
  standalone: true,
  imports: [
    FormsModule,
    RouterLink,
    ButtonComponent,
    CheckboxComponent,
    DialogComponent,
    FormFieldComponent,
    InputDirective,
    LoadStateComponent,
    NoTagTriggerWarningComponent,
    ReleaseBuildPickerComponent,
    SelectComponent,
    SubmitDirective,
    VersionExistsErrorComponent,
  ],
  templateUrl: './create-release-dialog.component.html',
  styleUrl: './create-release-dialog.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class CreateReleaseDialogComponent {
  private sbom = inject(SbomApiService);
  private tasks = inject(TasksService);
  private router = inject(Router);
  private downloadBuildSbom = createDownloadBuildSbom();

  release = model<CreateReleaseInput | null>(null);
  protected opened = signal<CreateReleaseInput | null>(null);
  protected taskProducts = signal<TaskProducts>({});
  private picker = viewChild(ReleaseBuildPickerComponent);
  protected readonly links = links;
  protected readonly noTaskTriggerAccess = buildTaskTriggerAccess(undefined);

  protected chosenProduct = signal<string | null>(null);
  protected typedName = signal<string | null>(null);
  protected typedVersion = signal<string | null>(null);
  protected createsTagReleases = signal(true);
  protected tagPatterns = signal(defaultTagPatterns);
  protected checksNextRelease = signal(true);
  protected typedBranch = signal<string | null>(null);
  protected saving = signal(false);
  protected error = signal<string | null>(null);
  protected existingRelease = signal<ExistingRelease | null>(null);

  protected products = computed(() => this.taskProducts().products ?? []);
  protected productOptions = computed(() => [
    ...this.products().map(({ id, name }) => ({ label: name, value: id })),
    { label: 'New product', value: newProduct },
  ]);
  protected productId = computed(() => {
    const chosen = this.chosenProduct();
    if (chosen) return chosen;
    const { product, packages } = this.opened() ?? {};
    if (product && this.products().some(({ id }) => id === product)) return product;
    const suggested = packages?.length
      ? this.products().find((existing) => packages.some((name) => existing.packages.includes(name)))
      : this.products()[0];
    return suggested?.id ?? newProduct;
  });
  protected product = computed(() => this.products().find(({ id }) => id === this.productId()) ?? null);
  protected preferredPackages = computed(() => {
    const { packages } = this.opened() ?? {};
    const product = this.product();
    return product && !packages?.some((name) => product.packages.includes(name)) ? product.packages : packages ?? [];
  });
  protected typedPatterns = computed(() => (this.createsTagReleases() ? splitList(this.tagPatterns()) : []));
  private patterns = computed(() => this.product()?.tag_patterns ?? this.typedPatterns());
  protected tagBuilds = injectTagBuilds(() => {
    const opened = this.opened();
    return opened && this.taskProducts().products ? { project: opened.project, task: opened.task, patterns: this.patterns() } : null;
  });
  protected mainBranch = computed(() => {
    const builds = this.tagBuilds();
    return builds === undefined ? undefined : builds?.initial_branch ?? null;
  });
  protected nextReleaseBranch = computed(() => this.typedBranch() ?? this.mainBranch() ?? '');

  protected evaluation = computed(() => this.picker()?.evaluation() ?? null);
  protected packagesSettled = computed(() => !!this.picker()?.packagesSettled());
  protected hasNoEvaluation = computed(() => !!this.picker()?.hasNoEvaluation());
  protected selected = computed(() => this.picker()?.selected() ?? []);
  private entryPoints = computed(() => this.picker()?.selectedEntryPoints() ?? []);
  protected onlyEntryPoint = computed(() => (this.entryPoints().length === 1 ? this.entryPoints()[0] : null));
  private suggestedName = computed(() => {
    const first = this.entryPoints().find((entryPoint) => entryPoint.eval === this.selected()[0]);
    return first ? suggestProductName(first, this.opened()?.task ?? '') : '';
  });
  private suggestedVersion = computed(() =>
    suggestVersionFromRef(this.evaluation()?.git_ref, this.patterns())
      ?? this.entryPoints().find(({ version }) => version)?.version
      ?? '');
  protected name = computed(() => this.typedName() ?? this.suggestedName());
  protected version = computed(() => this.typedVersion() ?? this.suggestedVersion());
  protected versionError = computed(() => {
    const version = this.version().trim();
    return version && !isValidReleaseVersion(version) ? invalidReleaseVersionText : null;
  });
  protected changesProductPackages = computed(() => {
    const product = this.product();
    const selected = this.selected();
    return !!product && selected.length > 0
      && (selected.length !== product.packages.length || selected.some((name) => !product.packages.includes(name)));
  });
  protected blockedReason = computed(() => {
    if (!this.evaluation()) return 'The evaluations are not loaded';
    if (!this.selected().length) return 'Select at least one package';
    if (!this.product() && !this.name().trim()) return 'Enter a name for the product';
    if (!this.version().trim()) return 'Enter a version';
    return this.versionError() ? 'Fix the version' : null;
  });

  constructor() {
    effect(() => {
      const release = this.release();
      if (release) untracked(() => this.reset(release));
    });
    toObservable(this.opened).pipe(
      switchMap((opened) => (opened ? this.loadTaskProducts(opened) : of<TaskProducts>({}))),
      takeUntilDestroyed(),
    ).subscribe((loaded) => this.taskProducts.set(loaded));
  }

  protected isChanged(): boolean {
    const typed = [this.chosenProduct(), this.typedName(), this.typedVersion(), this.typedBranch()].some((value) => value !== null);
    return typed || !!this.picker()?.isTouched() || this.tagPatterns() !== defaultTagPatterns
      || !this.createsTagReleases() || !this.checksNextRelease();
  }

  protected retry(): void {
    this.opened.update((opened) => opened && { ...opened });
  }

  protected forgetAfterClose(): void {
    if (!this.release()) this.opened.set(null);
  }

  protected chooseProduct(product: string): void {
    this.chosenProduct.set(product);
    this.existingRelease.set(null);
  }

  protected typeVersion(version: string): void {
    this.typedVersion.set(version);
    this.existingRelease.set(null);
  }

  protected downloadPlainSbom(): void {
    const entryPoint = this.onlyEntryPoint();
    if (entryPoint) this.downloadBuildSbom({ id: entryPoint.build_id, fileName: entryPoint.derivation_path.replace(/\.drv$/, '') });
  }

  protected create(): void {
    const opened = this.opened();
    const evaluation = this.evaluation();
    if (this.saving() || this.blockedReason() || !opened || !evaluation) return;
    const version = this.version().trim();
    const packages = this.selected();
    const { project, task } = opened;
    this.saving.set(true);
    this.error.set(null);
    this.existingRelease.set(null);
    this.sbom.createRelease(project, task, { product: this.getReleaseProduct(), version, evaluation: evaluation.id, packages }).subscribe({
      next: (release) => {
        this.saving.set(false);
        this.release.set(null);
        this.router.navigateByUrl(links.release(project, task, release.product, release.id));
      },
      error: (error: unknown) => {
        this.saving.set(false);
        const existing = error instanceof ApiError ? error.existingReleaseId : undefined;
        const product = this.product();
        if (existing && product) this.existingRelease.set({ version, link: links.release(project, task, product.id, existing) });
        else this.error.set(apiErrorMessage(error, 'Failed to create the release.'));
      },
    });
  }

  private getReleaseProduct(): ReleaseRequest['product'] {
    const product = this.product();
    if (product) return { existing: product.id };
    const branch = this.checksNextRelease() ? this.nextReleaseBranch().trim() : '';
    return {
      new: {
        name: this.name().trim(),
        packages: this.selected(),
        tag_patterns: this.typedPatterns(),
        next_release_branch: branch || null,
      },
    };
  }

  private loadTaskProducts({ project, task }: CreateReleaseInput) {
    return forkJoin({ answer: this.sbom.getTaskProducts(project, task), details: this.tasks.getTaskInfo(project, task) }).pipe(
      map(({ answer, details }): TaskProducts => ({
        products: answer.products,
        access: buildTaskTriggerAccess(details),
      })),
      catchError((error: unknown) => of<TaskProducts>({ error })),
      startWith<TaskProducts>({}),
    );
  }

  private reset(release: CreateReleaseInput): void {
    this.taskProducts.set({});
    this.opened.set({ ...release });
    this.chosenProduct.set(null);
    this.typedName.set(null);
    this.typedVersion.set(null);
    this.createsTagReleases.set(true);
    this.tagPatterns.set(defaultTagPatterns);
    this.checksNextRelease.set(true);
    this.typedBranch.set(null);
    this.error.set(null);
    this.existingRelease.set(null);
  }
}
