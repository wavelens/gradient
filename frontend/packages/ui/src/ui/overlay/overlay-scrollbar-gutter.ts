/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { OverlayRef } from '@angular/cdk/overlay';

/// CDK can measure the `right` offset from `clientWidth`. Empty reserved scrollbar gutters make the fixed container of
/// the pane narrower by that amount. The margin can shift the pane or the host element with the `right` offset back by
/// that difference.
export function shiftPaneForScrollbarGutter(ref: OverlayRef, positionedElement: HTMLElement = ref.overlayElement): void {
  const container = ref.hostElement.parentElement;
  const root = positionedElement.ownerDocument.documentElement;
  if (container) positionedElement.style.marginRight = `${container.clientWidth - root.clientWidth}px`;
}
