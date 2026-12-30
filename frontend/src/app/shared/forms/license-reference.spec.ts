/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { buildLicenseReference } from './license-reference';

describe('buildLicenseReference', () => {
  it('uses only characters SPDX allows', () => {
    expect(buildLicenseReference('Acme GmbH', 'Internal 1.0')).toBe('LicenseRef-Acme-GmbH-Internal-1.0');
    expect(buildLicenseReference('A', 'x'.repeat(300))).toHaveLength(200);
  });

  it('names that differ only in vowel signs get different IDs', () => {
    expect(buildLicenseReference('Acme', 'कि')).not.toBe(buildLicenseReference('Acme', 'की'));
    expect(buildLicenseReference('Acme', 'ที่')).not.toBe(buildLicenseReference('Acme', 'ที'));
    expect(buildLicenseReference('Acme', 'か\u3099')).toBe(buildLicenseReference('Acme', 'が'));
    expect(buildLicenseReference('Acme', 'Cafe\u0301')).toBe('LicenseRef-Acme-Cafe');
  });

  it('names in any script get their own ID', () => {
    expect(buildLicenseReference('株式会社', '内部')).toBe('LicenseRef-682A-5F0F-4F1A-793E-5185-90E8');
    expect(buildLicenseReference('Acme', 'Лицензия 1.0')).not.toBe(buildLicenseReference('Acme', 'Договор 1.0'));
    expect(buildLicenseReference('Müller Groß™', 'Café')).toBe('LicenseRef-Muller-Gro-Cafe');
  });
});
