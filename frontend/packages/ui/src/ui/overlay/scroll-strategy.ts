/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ScrollStrategy } from '@angular/cdk/overlay';

type PageStyle = Partial<Pick<CSSStyleDeclaration, 'overflow' | 'paddingInlineEnd' | 'scrollbarGutter'>>;

function setPageStyleUntilLastRelease(getStyle: () => PageStyle): () => () => void {
  let holderCount = 0;
  let style: PageStyle = {};
  return () => {
    const page = document.documentElement;
    if (++holderCount === 1) Object.assign(page.style, (style = getStyle()));
    let released = false;
    return () => {
      if (released) return;
      released = true;
      if (--holderCount === 0) for (const property of Object.keys(style)) page.style[property as keyof PageStyle] = '';
    };
  };
}

export const lockScroll = setPageStyleUntilLastRelease(() => ({ overflow: 'hidden' }));

const replaceScrollbarGutterWithPadding = setPageStyleUntilLastRelease(() => ({
  scrollbarGutter: 'auto',
  paddingInlineEnd: `${window.innerWidth - document.documentElement.getBoundingClientRect().width}px`,
}));

/// Lock scroll without moving the page. Block strategies in CDK scroll back to the old offset on dialog close. Dialog actions navigate to another page and that scroll back cancels the scroll to top.
export class HtmlOverflowHiddenScrollStrategy implements ScrollStrategy {
  private releases: (() => void)[] = [];

  attach(): void {}

  enable(): void {
    if (!this.releases.length) this.releases = [replaceScrollbarGutterWithPadding(), lockScroll()];
  }

  disable(): void {
    this.releases.forEach((release) => release());
    this.releases = [];
  }

  detach(): void {
    this.disable();
  }
}
