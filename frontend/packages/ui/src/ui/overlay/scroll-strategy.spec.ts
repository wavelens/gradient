/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { HtmlOverflowHiddenScrollStrategy, lockScroll } from './scroll-strategy';

describe('HtmlOverflowHiddenScrollStrategy', () => {
  const overflow = () => document.documentElement.style.overflow;

  afterEach(() => {
    vi.restoreAllMocks();
    document.documentElement.removeAttribute('style');
  });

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

  it('covers the whole window and holds the page in place with a padding as wide as the scrollbar', () => {
    const { style } = document.documentElement;
    vi.spyOn(document.documentElement, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, 0, window.innerWidth - 15, 100));
    const release = lockScroll();
    expect(style.scrollbarGutter).toBe('');
    const dialog = new HtmlOverflowHiddenScrollStrategy();
    dialog.enable();
    expect(style.scrollbarGutter).toBe('auto');
    expect(style.paddingInlineEnd).toBe('15px');
    dialog.disable();
    expect(overflow()).toBe('hidden');
    release();
    expect(style.scrollbarGutter).toBe('');
    expect(style.paddingInlineEnd).toBe('');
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
