/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { ProductResponse, PublishedSbom, ReleaseSummary } from '@core/models';


export interface AttachmentStatusTextAndLink {
  text: string;
  url: string | null;
  canTryAgain: boolean;
}

export function getAttachmentStatusTextAndLink(
  published: Pick<PublishedSbom, 'attachment_status' | 'attachment_message' | 'attachment_url'>,
  release: Pick<ReleaseSummary, 'git_tag_name'>,
  product: Pick<ProductResponse, 'attach_to_git_host_release'>,
  gitHostName: string,
): AttachmentStatusTextAndLink | null {
  const state = (text: string, canTryAgain: boolean) => ({ text, url: published.attachment_url ?? null, canTryAgain });
  switch (published.attachment_status) {
    case 'Attached':
      return state(`Attached to release ${release.git_tag_name} on ${gitHostName}`, false);
    case 'NoRelease':
      return state(`No release for ${release.git_tag_name} on ${gitHostName} yet`, true);
    case 'Failed':
      return state(`Not attached: ${published.attachment_message ?? 'The Git host gave no reason.'}`, true);
    case 'Waiting':
      return state(`Waiting for ${gitHostName}`, false);
    default:
      return product.attach_to_git_host_release && !release.git_tag_name ? state('Built without a tag, not attached', false) : null;
  }
}
