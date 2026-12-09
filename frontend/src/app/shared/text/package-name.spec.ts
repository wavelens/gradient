/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { packageNameFromDerivationPath, shortenHexRuns } from './package-name';

describe('packageNameFromDerivationPath', () => {
  it('drops the store directory, the hash and the .drv suffix', () => {
    expect(packageNameFromDerivationPath('/nix/store/abc123-hello-2.12.drv')).toBe('hello-2.12');
  });

  it('accepts a bare store file name', () => {
    expect(packageNameFromDerivationPath('abc123-zlib.drv')).toBe('zlib');
  });
});

describe('shortenHexRuns', () => {
  it('cuts a commit hash to seven characters and keeps versions', () => {
    expect(shortenHexRuns('cb41cbfe717e2a9d0c1f4e3b5a6d7c8e9f0a1341.tar.gz')).toBe('cb41cbf.tar.gz');
    expect(shortenHexRuns('musl-1.2.6.tar.gz')).toBe('musl-1.2.6.tar.gz');
  });
});
