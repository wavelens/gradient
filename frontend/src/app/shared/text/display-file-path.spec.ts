/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { toDisplayFilePath, toDisplayFilePaths } from './display-file-path';

describe('toDisplayFilePath', () => {
  it('starts inside the source archive', () => {
    expect(toDisplayFilePath('src!/linux-7.3/COPYING')).toBe('linux-7.3/COPYING');
    expect(toDisplayFilePath('srcs.0!/LICENSE')).toBe('LICENSE');
    expect(toDisplayFilePath('src!/vendor/ring.crate!/ring/Cargo.lock')).toBe('vendor/ring.crate/ring/Cargo.lock');
  });

  it('names the program instead of the package list inside it', () => {
    expect(toDisplayFilePath('out/bin/rg!/.dep-v0')).toBe('out/bin/rg');
    expect(toDisplayFilePath('src!/tools/helper!/.go.buildinfo')).toBe('tools/helper');
  });

  it('names the source folder when another file looks the same', () => {
    expect(toDisplayFilePath('srcs.0!/app/Cargo.lock', ['srcs.1!/app/Cargo.lock'])).toBe('srcs.0/app/Cargo.lock');
    expect(toDisplayFilePath('srcs.0!/app/Cargo.lock', ['srcs.0!/app/Cargo.lock', 'srcs.1!/Cargo.lock'])).toBe('app/Cargo.lock');
    expect(toDisplayFilePath('src!/rg!/.dep-v0', ['src!/rg'])).toBe('src!/rg!/.dep-v0');
  });

  it('keeps other paths and texts', () => {
    for (const path of ['src/web/yarn.lock', 'Cargo.lock', 'nixpkgs', 'README', 'src/wow!.txt', '']) expect(toDisplayFilePath(path)).toBe(path);
  });
});

describe('toDisplayFilePaths', () => {
  it('names the source folder only for the files that look the same', () => {
    expect(toDisplayFilePaths(['srcs.0!/LICENSE', 'src!/COPYING', 'srcs.1!/LICENSE'])).toEqual(['srcs.0/LICENSE', 'COPYING', 'srcs.1/LICENSE']);
  });
});
