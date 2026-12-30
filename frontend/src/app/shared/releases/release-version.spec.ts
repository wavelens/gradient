/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { isValidReleaseVersion, suggestVersionFromRef } from './release-version';

describe('suggestVersionFromRef', () => {
  it.each([
    ['v2.4.0', ['v*'], '2.4.0'],
    ['gateway-cli-v1.2.0', ['gateway-cli-v*'], '1.2.0'],
    ['gateway-cli-v1.2.0', ['!*-rc*', 'v*', 'gateway-cli-*'], '1.2.0'],
    ['v2.4.0', [], '2.4.0'],
    ['2.4.0-rc1', ['!*-rc*'], '2.4.0-rc1'],
    ['release/2.0 b', ['release/*'], '2.0-b'],
  ])('reads %s with the patterns %s as %s', (ref, patterns, version) => {
    expect(suggestVersionFromRef(ref, patterns)).toBe(version);
  });

  it.each(['main', 'vista', 'release-', '', null])('finds no version in %s', (ref) => {
    expect(suggestVersionFromRef(ref, ['v*', '*'])).toBeNull();
  });
});

describe('isValidReleaseVersion', () => {
  it('accepts the characters of a version and at most 128 of them', () => {
    expect(isValidReleaseVersion('2.4.0-rc1+build_7~a')).toBe(true);
    expect(isValidReleaseVersion('a'.repeat(128))).toBe(true);
    for (const refused of ['', '2.4 beta', '2/4', 'ä', 'a'.repeat(129)]) expect(isValidReleaseVersion(refused)).toBe(false);
  });
});
