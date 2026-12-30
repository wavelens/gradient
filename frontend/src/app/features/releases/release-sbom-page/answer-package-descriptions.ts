/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { AnswerSummary, HistoryAnswer, PackageField } from '@core/models';
import { plural, toDisplayFilePath } from '@shared/text';
import { listNames } from '../package-question-step/question-choices';

export const packageFieldLabels: Record<PackageField, string> = {
  name: 'Name',
  version: 'Version',
  license: 'License',
  declared_license: 'Declared license',
  creator: 'Creator',
  purl: 'Package URL',
  cpe: 'CPE',
  source_url: 'Source URL',
  contents: 'Contents',
  included: 'Not part of the product',
  added_packages: 'Added packages',
};

const contentsQuestionLabels: Record<string, string> = {
  'static-libraries': 'Libraries inside programs',
  'remaining-source-files': 'Other files',
  sources: 'Source',
};

export function contentsQuestionLabel(question: string | null | undefined): string {
  const text = question ?? '';
  return contentsQuestionLabels[text] ?? (toDisplayFilePath(text.replace(/^(use-)?lock-file:/, '')).split('/').pop() || packageFieldLabels.contents);
}

export function describeAnswerValue(value: AnswerSummary): string {
  switch (value.type) {
    case 'text':
      return value.text;
    case 'no_version':
      return 'It has no version';
    case 'not_part_of_product':
      return 'Not part of the product';
    case 'no_other_packages':
      return 'No other packages';
    case 'lists_no_packages':
      return 'It lists no packages';
    case 'use_lock_file':
      return 'Use the lock file';
    case 'unread_lines_are_no_packages':
      return 'Lines that could not be read are no packages';
    case 'package':
      return `Contains the packages of ${value.name}`;
    case 'packages':
      return plural(value.package_count, 'package');
    case 'uploaded_sbom':
      return `Uploaded SBOM, ${plural(value.package_count, 'package')}`;
    case 'libraries':
      return listNames(value.names) || 'None of these';
  }
}

export function describeAnswer({ field, question, value }: HistoryAnswer): string {
  if (field === 'included') return packageFieldLabels.included;
  if (field === 'added_packages') return `${question === 'not-delivered' ? 'Needed, but not delivered' : packageFieldLabels.added_packages}: ${describeAnswerValue(value)}`;
  return `${field === 'contents' ? contentsQuestionLabel(question) : packageFieldLabels[field]}: ${describeAnswerValue(value)}`;
}

export function getPlainPackageName(id: string): string {
  return id.replace(/^[a-z][a-z0-9.+-]*:/, '').replace(/(.)@[^@]*$/, '$1');
}
