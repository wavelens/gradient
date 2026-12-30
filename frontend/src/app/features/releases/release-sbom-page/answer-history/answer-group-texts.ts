/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { AnswerGroup } from '@core/models';
import { plural } from '@shared/text';
import { describeAnswer, getPlainPackageName, packageFieldLabels } from '../answer-package-descriptions';

const packageNamesInRow = 2;

export interface AnswerRowSummary {
  title: string;
  packages: string;
  reason: string | null;
}

export function summarizeAnswerRow({ answers }: Pick<AnswerGroup, 'answers'>, nameOf: (id: string) => string): AnswerRowSummary {
  const only = <T>(values: T[]): T | null => (new Set(values).size === 1 ? values[0] : null);
  const names = [...new Set(answers.map((answer) => getPlainPackageName(nameOf(answer.package))))];
  const field = only(answers.map((answer) => answer.field));
  const more = names.length - packageNamesInRow;
  return {
    title: only(answers.map(describeAnswer)) ?? (field ? `${packageFieldLabels[field]}: ${plural(answers.length, 'answer')}` : plural(answers.length, 'answer')),
    packages: more > 0 ? `${names.slice(0, packageNamesInRow).join(', ')} and ${more} more` : names.join(' and '),
    reason: only(answers.map(({ reason }) => reason ?? null)),
  };
}

export function mergeAnswerGroups(newest: readonly AnswerGroup[], known: readonly AnswerGroup[]): AnswerGroup[] {
  const last = newest.at(-1)?.answer_group_id;
  const end = known.findIndex(({ answer_group_id: id }) => id === last);
  return end < 0 ? [...newest] : [...newest, ...known.slice(end + 1)];
}
