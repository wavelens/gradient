/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { buildPackageRow } from '../sbom-page.testing';
import { fillFreeLicenseParts, hasLicenseOfPart, toLicenseParts } from './license-parts';

const licenses = ['MIT', 'Apache-2.0', 'BSD-3-Clause', 'Zlib', 'curl', 'ISC', 'MPL-2.0', 'blessing', 'EPL-2.0', '0BSD'].map((expression, index) => ({ expression, packages: 20 - index }));
const barColorLicenses = fillFreeLicenseParts([], licenses);

describe('toLicenseParts', () => {
  it('one part per license, small ones as Other, missing ones at the end', () => {
    const parts = toLicenseParts(licenses, 5, barColorLicenses);
    expect(parts.map(({ label }) => label)).toEqual(['MIT', 'Apache-2.0', 'BSD-3-Clause', 'Zlib', 'Other', 'No license']);
    expect(parts[4]).toMatchObject({ packages: 81, expressions: new Set(['curl', 'ISC', 'MPL-2.0', 'blessing', 'EPL-2.0', '0BSD']) });
    expect(parts.reduce((sum, { pct }) => sum + pct, 0)).toBeCloseTo(100);
  });

  it('gives every part a color of its own', () => {
    expect(new Set(toLicenseParts(licenses, 5, barColorLicenses).map(({ color }) => color)).size).toBe(6);
  });

  it('finds the packages of a part', () => {
    const parts = toLicenseParts(licenses, 5, barColorLicenses);
    const [other, missing] = parts.slice(4);
    expect(hasLicenseOfPart(buildPackageRow('mosquitto@2', { license: 'EPL-2.0' }), other)).toBe(true);
    expect(hasLicenseOfPart(buildPackageRow('ring@0.17.8'), other)).toBe(false);
    expect(hasLicenseOfPart(buildPackageRow('ring@0.17.8'), missing)).toBe(true);
    expect(hasLicenseOfPart(buildPackageRow('postgres@16', { delivered: false }), missing)).toBe(false);
  });

  it('keeps the part and the color of a license when others overtake it', () => {
    const later = licenses.map((license) => ({ ...license, packages: license.expression === '0BSD' ? 100 : license.packages }));
    const colorOf = (parts: ReturnType<typeof toLicenseParts>, name: string) => parts.find(({ label }) => label === name)?.color;
    const kept = fillFreeLicenseParts(barColorLicenses, later);
    expect(kept).toEqual(barColorLicenses);
    expect(colorOf(toLicenseParts(later, 5, kept), 'Zlib')).toBe(colorOf(toLicenseParts(licenses, 5, barColorLicenses), 'Zlib'));
  });

  it('gives the place of a license without packages to the largest of the others', () => {
    expect(fillFreeLicenseParts(barColorLicenses, licenses.filter(({ expression }) => expression !== 'MIT'))).toEqual(['curl', 'Apache-2.0', 'BSD-3-Clause', 'Zlib']);
  });

  it('is empty without packages', () => {
    expect(toLicenseParts([], 0, [])).toEqual([]);
  });
});
