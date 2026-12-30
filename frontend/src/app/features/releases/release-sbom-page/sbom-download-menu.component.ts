/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, inject, input } from '@angular/core';
import type { ReleaseSummary } from '@core/models';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { getEntryPointShortName } from '@features/tasks/task-detail/entry-point-groups';
import { ButtonComponent, MenuComponent, type MenuItem } from '@gradient/ui/ui';
import { createDownloadBuildSbom } from '@shared/evaluation';
import { createDownloadReleaseSbom, sbomFileFormats } from './create-download-release-sbom';

@Component({
  selector: 'app-sbom-download-menu',
  imports: [ButtonComponent, MenuComponent],
  template: `
    @if (items().length) {
      <button grButton type="button" severity="secondary" icon="download" label="Download" aria-haspopup="menu" (click)="menu.toggle($event)"></button>
      <gr-menu #menu [model]="items()" />
    }
  `,
  styles: `:host { display: contents; }`,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class SbomDownloadMenuComponent {
  private readonly api = inject(SbomApiService);
  private readonly notify = inject(NotifyService);
  private readonly downloadReleaseSbom = createDownloadReleaseSbom();
  private readonly downloadBuildSbom = createDownloadBuildSbom();

  readonly project = input.required<string>();
  readonly task = input.required<string>();
  readonly release = input.required<ReleaseSummary>();

  protected readonly items = computed<MenuItem[]>(() => {
    const release = this.release();
    const { published, evaluation, state } = release;
    const isReady = state.type === 'ready';
    const documentVersion = published && !(isReady && release.changed_since_published) ? published.document_version : null;
    const files = documentVersion || isReady
      ? sbomFileFormats.map(({ format, label }): MenuItem => ({
          label: documentVersion ? `${label}, SBOM ${documentVersion}` : `${label} (draft)`,
          command: () => this.downloadReleaseSbom(release, format, documentVersion),
        }))
      : [];
    if (!evaluation || state.type === 'build_removed') return files;
    return [...files, ...(files.length ? [{ separator: true }] : []), { label: 'Plain SBOM of this build', command: () => this.downloadPlainSboms(evaluation) }];
  });

  private downloadPlainSboms(evaluation: string): void {
    const { packages } = this.release();
    const failed = (error: unknown) => this.notify.failure('Failed to load the packages of the build', error);
    this.api.loadAllEntryPoints(this.project(), this.task(), evaluation).subscribe({
      next: (entryPoints) => {
        const builds = entryPoints.filter((entryPoint) => packages.includes(entryPoint.eval));
        if (!builds.length) failed(null);
        for (const build of builds) this.downloadBuildSbom({ id: build.build_id, fileName: getEntryPointShortName(build.eval) });
      },
      error: failed,
    });
  }
}
