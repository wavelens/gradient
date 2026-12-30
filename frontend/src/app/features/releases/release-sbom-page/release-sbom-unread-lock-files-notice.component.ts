/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, computed, input, linkedSignal } from '@angular/core';
import { RouterLink } from '@angular/router';
import { unreadLockFilesText } from '@shared/releases';
import { links } from '@shared/routing';
import { toDisplayFilePaths } from '@shared/text';
import { splitMessageIntoMonoParts } from '../release-status-description/release-status-description.component';

@Component({
  selector: 'app-release-sbom-unread-lock-files-notice',
  imports: [RouterLink],
  template: `
    @if (longestNoticeText(); as longest) {
      <p class="longest" aria-hidden="true">{{ longest }}@if (canEdit()) { {{ readerLinkLabel }}}</p>
      <p role="status">
        <span>@for (part of parts(); track $index) {<span [class.mono]="part.mono">{{ part.text }}</span>}</span>
        @if (unreadLockFiles().length && canEdit()) {
          &ngsp;<a [routerLink]="links.projectPage(project(), 'sbom')">{{ readerLinkLabel }}</a>
        }
      </p>
    }
  `,
  styleUrl: './release-sbom-unread-lock-files-notice.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ReleaseSbomUnreadLockFilesNoticeComponent {
  readonly project = input.required<string>();
  readonly unreadLockFiles = input.required<readonly string[]>();
  readonly canEdit = input(false);

  protected readonly links = links;
  protected readonly readerLinkLabel = 'Change the reader if files remain unread';
  protected readonly longestNoticeText = linkedSignal<string | null, string | null>({
    source: () => unreadLockFilesText(this.unreadLockFiles()),
    computation: (text, previous) => ((previous?.value?.length ?? 0) > (text?.length ?? 0) ? previous!.value : text),
  });
  protected readonly parts = computed(() =>
    splitMessageIntoMonoParts(unreadLockFilesText(this.unreadLockFiles()) ?? 'The server has now read all lock files.', toDisplayFilePaths(this.unreadLockFiles())));
}
