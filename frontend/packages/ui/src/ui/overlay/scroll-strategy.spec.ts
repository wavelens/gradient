/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { HtmlOverflowHiddenScrollStrategy, lockScroll } from './scroll-strategy';

describe('HtmlOverflowHiddenScrollStrategy', () => {
  const overflow = () => document.documentElement.style.overflow;

  it('lets the page scroll again after two dialogs that overlapped', () => {
    const first = new HtmlOverflowHiddenScrollStrategy();
    const second = new HtmlOverflowHiddenScrollStrategy();
    first.enable();
    second.enable();
    first.detach();
    expect(overflow()).toBe('hidden');
    second.detach();
    expect(overflow()).toBe('');
  });

  it('keeps the page locked while a page holds the lock and a dialog closes', () => {
    const release = lockScroll();
    const dialog = new HtmlOverflowHiddenScrollStrategy();
    dialog.enable();
    dialog.enable();
    dialog.disable();
    dialog.detach();
    expect(overflow()).toBe('hidden');
    release();
    release();
    expect(overflow()).toBe('');
  });
});
