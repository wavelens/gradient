/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { Signal, WritableSignal } from '@angular/core';
import type { Observable } from 'rxjs';
import type { AnswerGroup, AnswerScope, ManufacturerResponse, ProjectLicense, ProjectLockFileParser, ReleaseSummary, ReleaseVersion, SaveAnswersResponse } from '@core/models';
import { ApiError, apiErrorMessage } from '@core/services/api.service';
import type { SentAnswerResult } from '../package-question-step/submit-question-answer';
import type { OpenQuestionId } from './open-sbom-questions-by-kind';
import type { UnsavedValueDraft } from './package-values/value-change-question';
import type { SbomChangeSender } from './sbom-change-sender';

export interface ReleaseAnswerContext {
  project: string;
  task: string;
  release: string;
  evaluation: string | null;
  changeSender: SbomChangeSender;
  nameOf: (id: string) => string;
  canEdit: boolean;
  manufacturer: ManufacturerResponse | null;
  customLicenses: ProjectLicense[];
  readers: ProjectLockFileParser[];
  otherReleases: ReleaseSummary[];
  releasesByVersion: ReleaseVersion[];
  releaseScope: AnswerScope;
  saving: Signal<boolean>;
  unsavedValueDrafts: WritableSignal<ReadonlyMap<string, UnsavedValueDraft>>;
  runWhileSaving: <T>(request: Observable<T>) => Observable<T>;
  showAnswerSaved: (result: SentAnswerResult, answered: readonly OpenQuestionId[]) => void;
  undoSavedAnswersAfterSave: (group: AnswerGroup) => Observable<SaveAnswersResponse | null>;
  onLicenseCreated: (license: ProjectLicense) => void;
  onManufacturerSaved: (manufacturer: ManufacturerResponse) => void;
  reloadAndShow: () => Observable<unknown>;
  reloadOnReleaseChange: () => void;
}

export function isReleaseChangedMeanwhile(error: unknown): boolean {
  return error instanceof ApiError && error.code === 'release_changed_meanwhile';
}

export function needsReloadAfterRefusedChange(error: unknown): boolean {
  return error instanceof ApiError && [400, 404, 409].includes(error.status);
}

export function undoErrorText(error: unknown): string {
  if (isReleaseChangedMeanwhile(error)) return 'Another person or a newer build changed this release. The answer did not change. Undo again.';
  return apiErrorMessage(error, 'Failed to undo the answer');
}

export function answerErrorText(error: unknown, fallback: string): string {
  if (isReleaseChangedMeanwhile(error)) return 'Another person or a newer build changed this release. Check your input and save again.';
  return apiErrorMessage(error, fallback);
}
