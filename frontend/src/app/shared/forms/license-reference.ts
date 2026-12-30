/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

export function buildLicenseReference(company: string, name: string): string {
  const parts = [company, name].map((text) =>
    text
      .normalize('NFC')
      .replace(/([\p{Script=Latin}\p{ASCII}])\p{M}+/gu, '$1')
      .replace(/(?![\p{Script=Latin}\p{ASCII}])[\p{L}\p{N}\p{M}]/gu, (letter) => `-${letter.codePointAt(0)!.toString(16).toUpperCase().padStart(4, '0')}-`)
      .normalize('NFD')
      .replace(/\p{M}/gu, '')
      .replace(/[^A-Za-z0-9.]+/g, '-')
      .replace(/^[-.]+|[-.]+$/g, ''),
  );
  return ['LicenseRef', ...parts.filter(Boolean)].join('-').slice(0, 200);
}
