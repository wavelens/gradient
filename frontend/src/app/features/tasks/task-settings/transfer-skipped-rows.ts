/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { TransferSkipped } from '@core/models';

export interface TransferSkippedRow {
  label: string;
  names: string;
}

export function buildTransferSkippedRows(skipped: TransferSkipped): TransferSkippedRow[] {
  const rows: [string, readonly string[] | undefined][] = [
    ['Licenses kept from the target project', skipped.conflicting_license_ids],
    ['Lock file readers kept from the target project', skipped.reader_conflict_patterns],
    ['Package answers kept from the target project', skipped.conflicting_package_names],
    ['File patterns not copied', skipped.missing_file_patterns],
  ];
  return rows.flatMap(([label, names]) => (names?.length ? [{ label, names: names.join(', ') }] : []));
}
