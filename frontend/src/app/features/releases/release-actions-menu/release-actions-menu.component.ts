/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, inject, input, output, signal, viewChild } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { RouterLink } from '@angular/router';
import { Observable } from 'rxjs';
import type { ProductResponse, ReleasePatchRequest, ReleaseSummary } from '@core/models';
import { ApiError, apiErrorMessage } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import {
  ButtonComponent,
  DialogComponent,
  FormFieldComponent,
  InputDirective,
  MenuButtonComponent,
  type MenuItem,
  MessageBannerComponent,
  SubmitDirective,
} from '@gradient/ui/ui';
import { ConfirmService } from '@shared/confirm';
import type { CreateReleaseInput } from '@shared/evaluation';
import { invalidReleaseVersionText, isValidReleaseVersion } from '@shared/releases';
import { links } from '@shared/routing';
import { createReadReleasePackagesAgain } from '../read-release-packages-again';
import { ReleaseBuildPickerComponent } from '../release-build-picker/release-build-picker.component';
import { type ExistingRelease, VersionExistsErrorComponent } from '../version-exists-error.component';

type ReleaseMenuDialog = 'change-version' | 'use-another-build' | 'hide-from-customer-page';

@Component({
  selector: 'app-release-actions-menu',
  standalone: true,
  imports: [
    FormsModule,
    RouterLink,
    ButtonComponent,
    DialogComponent,
    FormFieldComponent,
    InputDirective,
    MenuButtonComponent,
    MessageBannerComponent,
    SubmitDirective,
    ReleaseBuildPickerComponent,
    VersionExistsErrorComponent,
  ],
  templateUrl: './release-actions-menu.component.html',
  styles: `:host { display: contents; }`,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ReleaseActionsMenuComponent {
  private sbom = inject(SbomApiService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);

  project = input.required<string>();
  task = input.required<string>();
  product = input.required<ProductResponse>();
  release = input.required<ReleaseSummary>();
  canEdit = input(true, { transform: booleanAttribute });
  size = input<'small' | 'normal'>('small');
  text = input(false, { transform: booleanAttribute });
  menuEntriesAbove = input<readonly MenuItem[]>([]);
  changed = output<ReleaseSummary>();
  deleted = output<string>();
  dialogClosedFocusReturned = output<void>();
  createRelease = output<CreateReleaseInput>();

  private reading = createReadReleasePackagesAgain((release) => this.changed.emit(release));
  protected readonly links = links;
  protected picker = viewChild(ReleaseBuildPickerComponent);
  protected shownDialog = signal<ReleaseMenuDialog | null>(null);
  protected dialogVisible = signal(false);
  protected version = signal('');
  protected reason = signal('');
  protected saving = signal(false);
  protected error = signal<string | null>(null);
  protected existingRelease = signal<ExistingRelease | null>(null);

  protected title = computed(() => {
    const { name } = this.product();
    const { version } = this.release();
    return version ? `${name} ${version}` : `the next release of ${name}`;
  });
  protected items = computed<MenuItem[]>(() => {
    const above = this.menuEntriesAbove();
    const own = this.canEdit() ? this.buildReleaseItems(this.release()) : [];
    return [...above, ...(above.length && own.length ? [{ separator: true }] : []), ...own];
  });

  protected versionError = computed(() => {
    const version = this.version().trim();
    return version && !isValidReleaseVersion(version) ? invalidReleaseVersionText : null;
  });
  protected blockedReason = computed(() => {
    const dialog = this.shownDialog();
    if (dialog === 'change-version') {
      if (!this.version().trim()) return 'Enter a version';
      return this.versionError() ? 'Fix the version' : null;
    }
    if (dialog === 'use-another-build') {
      const picker = this.picker();
      if (!picker?.evaluation()) return 'The evaluations are not loaded';
      if (!picker.selected().length) return 'Select at least one package';
      if (!this.release().published) return null;
    }
    return this.reason().trim() ? null : 'Enter a reason';
  });

  openUseAnotherBuildDialog(): void {
    this.openDialog('use-another-build');
  }

  protected isBuildChanged(): boolean {
    return !!this.reason().trim() || !!this.picker()?.isTouched();
  }

  protected forgetDialog(): void {
    if (this.dialogVisible()) return;
    this.shownDialog.set(null);
    this.dialogClosedFocusReturned.emit();
  }

  protected typeVersion(version: string): void {
    this.version.set(version);
    this.existingRelease.set(null);
  }

  protected changeVersion(): void {
    if (this.blockedReason()) return;
    const version = this.version().trim();
    this.save(this.sbom.updateRelease(this.release().id, { version }), 'Failed to change the version.', (error) => {
      const existing = error instanceof ApiError ? error.existingReleaseId : undefined;
      if (existing) this.existingRelease.set({ version, link: links.release(this.project(), this.task(), this.product().id, existing) });
      return !!existing;
    });
  }

  protected useBuild(): void {
    const picker = this.picker();
    const evaluation = picker?.evaluation();
    if (!evaluation || this.blockedReason()) return;
    const changes: ReleasePatchRequest = { evaluation: evaluation.id, packages: picker!.selected() };
    if (this.release().published) changes.reason = this.reason().trim();
    this.save(this.sbom.updateRelease(this.release().id, changes), 'Failed to use this build.');
  }

  protected hideFromCustomerPage(): void {
    if (this.blockedReason()) return;
    this.save(this.sbom.setUnlistedReason(this.release().id, this.reason().trim()), 'Failed to hide the release.');
  }

  requestNewRelease(): void {
    this.dialogVisible.set(false);
    const { product, evaluation, packages, version } = this.release();
    const build = version ? {} : { evaluation: evaluation ?? undefined, packages: [...packages] };
    this.createRelease.emit({ project: this.project(), task: this.task(), product, ...build });
  }

  private openDialog(kind: ReleaseMenuDialog): void {
    this.version.set(this.release().version ?? '');
    this.reason.set('');
    this.error.set(null);
    this.existingRelease.set(null);
    this.shownDialog.set(kind);
    this.dialogVisible.set(true);
  }

  private save(request: Observable<ReleaseSummary>, failure: string, showNextToField: (error: unknown) => boolean = () => false): void {
    if (this.saving()) return;
    this.saving.set(true);
    this.error.set(null);
    request.subscribe({
      next: (release) => {
        this.saving.set(false);
        this.dialogVisible.set(false);
        this.changed.emit(release);
      },
      error: (error: unknown) => {
        this.saving.set(false);
        if (!showNextToField(error)) this.error.set(apiErrorMessage(error, failure));
      },
    });
  }

  private showOnCustomerPage(): void {
    this.sbom.setUnlistedReason(this.release().id, null).subscribe({
      next: (release) => this.changed.emit(release),
      error: (error: unknown) => this.notify.failure('Failed to show the release', error),
    });
  }

  private buildReleaseItems(release: ReleaseSummary): MenuItem[] {
    const hasBuild = !!release.evaluation && release.state.type !== 'build_removed';
    const readAgain: MenuItem[] = hasBuild ? [{ label: 'Read again', icon: 'refresh', command: () => this.reading.start(release.id) }] : [];
    if (!release.version) {
      return hasBuild ? [{ label: 'Create release', icon: 'add', command: () => this.requestNewRelease() }, ...readAgain] : [];
    }
    const hideOrShow: MenuItem = release.unlisted_reason
      ? { label: 'Show again', icon: 'visibility', command: () => this.showOnCustomerPage() }
      : { label: 'Hide from customer page', icon: 'visibility_off', command: () => this.openDialog('hide-from-customer-page') };
    return [
      ...readAgain,
      ...(release.published ? [] : [{ label: 'Change version', icon: 'edit', command: () => this.openDialog('change-version') }]),
      { label: 'Use another build', icon: 'swap_horiz', command: () => this.openUseAnotherBuildDialog() },
      ...(release.published ? [hideOrShow] : []),
      { separator: true },
      this.deleteItem(),
    ];
  }

  private deleteItem(): MenuItem {
    const disabledReason = this.release().published ? 'Published SBOMs must be kept' : null;
    return { label: 'Delete release', icon: 'delete', danger: true, disabledReason, command: () => this.deleteAfterConfirmation() };
  }

  private deleteAfterConfirmation(): void {
    const { id } = this.release();
    this.confirm.confirm({
      title: 'Delete release',
      target: this.title(),
      consequence: 'Its open questions and the answers for only this release are deleted. The build stays.',
      confirmLabel: 'Delete release',
      failure: 'Failed to delete the release.',
      isIrreversible: true,
      action: () => this.sbom.deleteRelease(id),
    }).subscribe(() => {
      this.notify.success('Release deleted');
      this.deleted.emit(id);
    });
  }
}
