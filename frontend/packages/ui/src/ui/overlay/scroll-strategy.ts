/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ScrollStrategy } from '@angular/cdk/overlay';

let lockCount = 0;

export function lockScroll(): () => void {
  const page = document.documentElement;
  if (++lockCount === 1) page.style.overflow = 'hidden';
  let released = false;
  return () => {
    if (released) return;
    released = true;
    if (--lockCount === 0) page.style.overflow = '';
  };
}

/// Lock scroll without moving the page. Block strategies in CDK scroll back to the old offset on dialog close. Dialog actions navigate to another page and that scroll back cancels the scroll to top.
export class HtmlOverflowHiddenScrollStrategy implements ScrollStrategy {
  private releaseScrollLock: (() => void) | null = null;

  attach(): void {}

  enable(): void {
    this.releaseScrollLock ??= lockScroll();
  }

  disable(): void {
    this.releaseScrollLock?.();
    this.releaseScrollLock = null;
  }

  detach(): void {
    this.disable();
  }
}
