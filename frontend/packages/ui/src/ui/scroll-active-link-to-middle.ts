/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Signal, afterRenderEffect } from '@angular/core';

export function scrollActiveLinkToMiddleAfterRenderAndResize(
  activeLink: Signal<HTMLElement | null>,
  rowElement: () => HTMLElement | undefined,
  linkItems: Signal<unknown>,
): void {
  afterRenderEffect((onCleanup) => {
    linkItems();
    const link = activeLink();
    const row = rowElement();
    if (!link || !row) return;
    const rowFitsWithoutScrolling = () => row.clientWidth > 0 && row.scrollWidth <= row.clientWidth;
    const scrollActiveLinkToMiddle = () => {
      if (rowFitsWithoutScrolling()) return;
      const [linkBox, rowBox] = [link.getBoundingClientRect(), row.getBoundingClientRect()];
      row.scrollTo?.({ left: row.scrollLeft + linkBox.left + linkBox.width / 2 - rowBox.left - rowBox.width / 2 });
    };
    if (typeof ResizeObserver === 'undefined') return scrollActiveLinkToMiddle();
    const resizeObserver = new ResizeObserver(scrollActiveLinkToMiddle);
    resizeObserver.observe(link);
    resizeObserver.observe(row);
    onCleanup(() => resizeObserver.disconnect());
  });
}
