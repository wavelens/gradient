/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Observable, map } from 'rxjs';
import type { AnswerRequest } from '@core/models';
import { type SentAnswerResult, buildSavedAnswerResult } from '../package-question-step/submit-question-answer';
import type { SbomChangeSender } from './sbom-change-sender';

export function submitAnswers(
  sbomChangeSender: SbomChangeSender,
  answers: AnswerRequest[],
  otherReleases: readonly string[],
  savedText: string,
): Observable<SentAnswerResult> {
  const others = otherReleases.length ? { other_release_ids: [...otherReleases] } : {};
  return sbomChangeSender.saveAnswers({ answers, ...others }).pipe(map((reply) => buildSavedAnswerResult(sbomChangeSender, reply, savedText)));
}
