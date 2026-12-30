/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { KnownLicenses, normalizeLicenseExpression, searchLicensesByText } from './license-expression-parser';

const known: KnownLicenses = {
  licenses: { 'Apache-2.0': 'Apache License 2.0', 'GPL-2.0-or-later': 'GNU General Public License v2.0 or later', ISC: 'ISC License', MIT: 'MIT License', 'MIT-0': 'MIT No Attribution' },
  exceptions: { 'Classpath-exception-2.0': 'Classpath exception 2.0' },
  scancode: { 'mit-synopsys': 'MIT Synopsys License', 'intel-acpi': 'Intel ACPI SLA' },
  custom: [{ license_ref: 'LicenseRef-acme-Firmware', name: 'Acme firmware license' }],
};

const expressionOf = (text: string) => normalizeLicenseExpression(text, known).expression;
const wrongPartOf = (text: string) => {
  const { invalid } = normalizeLicenseExpression(text, known);
  return invalid && text.slice(invalid.start, invalid.end);
};

describe('normalizeLicenseExpression', () => {
  it('reads A OR B typed by hand and corrects upper and lower case', () => {
    expect(expressionOf('mit or apache-2.0')).toBe('MIT OR Apache-2.0');
    expect(expressionOf('  (MIT  and isc) OR gpl-2.0-or-later with classpath-exception-2.0 ')).toBe('(MIT AND ISC) OR GPL-2.0-or-later WITH Classpath-exception-2.0');
  });

  it('knows ScanCode licenses and the own licenses of the project', () => {
    expect(expressionOf('licenseref-scancode-intel-acpi AND LicenseRef-acme-firmware')).toBe('LicenseRef-scancode-intel-acpi AND LicenseRef-acme-Firmware');
    expect(wrongPartOf('LicenseRef-acme-Other')).toBe('LicenseRef-acme-Other');
  });

  it('marks the wrong part', () => {
    expect(wrongPartOf('MIT OR Apache2')).toBe('Apache2');
    expect(wrongPartOf('MIT Apache-2.0')).toBe('Apache-2.0');
    expect(wrongPartOf('MIT WITH ISC')).toBe('ISC');
    expect(wrongPartOf('(MIT OR ISC')).toBe('(');
    expect(wrongPartOf('MIT)')).toBe(')');
    expect(wrongPartOf('MIT, ISC')).toBe('MIT,');
  });

  it('allows + for later versions only once', () => {
    expect(expressionOf('apache-2.0+')).toBe('Apache-2.0+');
    expect(wrongPartOf('MIT OR gpl-2.0-or-later+')).toBe('gpl-2.0-or-later+');
  });

  it('marks the operator with nothing behind it', () => {
    expect(wrongPartOf('MIT OR')).toBe('OR');
    expect(wrongPartOf('OR MIT')).toBe('OR');
  });

  it('gives neither a result nor a wrong part for an empty text', () => {
    expect(normalizeLicenseExpression('   ', known)).toEqual({});
  });
});

describe('searchLicensesByText', () => {
  it('finds SPDX ids first, then ScanCode ones', () => {
    expect(searchLicensesByText('mit', known).map(({ id }) => id)).toEqual(['MIT', 'MIT-0', 'LicenseRef-scancode-mit-synopsys']);
  });

  it('finds own licenses before both lists and searches names', () => {
    expect(searchLicensesByText('firmware', known).map(({ id }) => id)).toEqual(['LicenseRef-acme-Firmware']);
    expect(searchLicensesByText('no attribution', known).map(({ id }) => id)).toEqual(['MIT-0']);
  });

  it('returns nothing for an empty text and at most the given number', () => {
    expect(searchLicensesByText(' ', known)).toEqual([]);
    expect(searchLicensesByText('i', known, 2)).toHaveLength(2);
  });
});
