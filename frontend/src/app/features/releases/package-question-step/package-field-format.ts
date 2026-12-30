/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { PackageField } from '@core/models';

export function getFieldFormatError(field: PackageField, value: string | null | undefined): string | null {
  const text = value?.trim();
  if (!text) return null;
  if (field === 'purl' && !text.startsWith('pkg:')) return 'A package URL starts with pkg:';
  if (field === 'cpe' && !text.startsWith('cpe:')) return 'A CPE starts with cpe:';
  if (field === 'source_url') {
    if (/\s/.test(text)) return 'A source URL has no spaces';
    if (!/^[^:]+:./.test(text)) return 'A source URL starts with https:// or another protocol';
  }
  return null;
}
