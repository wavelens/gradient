/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injector, afterNextRender } from '@angular/core';

export function moveFocusAfterDelete(list: HTMLElement, deletedIndex: number, injector: Injector): void {
  afterNextRender(() => {
    const nextRow = list.querySelectorAll('gr-row, gr-entry-row')[deletedIndex];
    const target = nextRow?.querySelector<HTMLElement>('button:not(:disabled)') ?? list.ownerDocument.querySelector<HTMLElement>('h1');
    target?.focus();
  }, { injector });
}
