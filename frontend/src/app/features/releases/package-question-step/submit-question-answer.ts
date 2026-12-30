/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Observable, catchError, defer, from, map, of, switchMap, tap, throwError } from 'rxjs';
import type {
  ChangeLockFileParserRequest, ManufacturerRequest, ManufacturerResponse, OpenQuestion, ProjectLicense, ProjectLockFileParser, SaveAnswersResponse,
} from '@core/models';
import { ApiError } from '@core/services/api.service';
import type { SbomApiService } from '@core/services/sbom-api.service';
import { buildLicenseReference } from '@shared/forms/license-reference';
import { readProgramAsBase64 } from '@shared/forms/read-program-as-base64';
import type { SbomChangeSender } from '../release-sbom-page/sbom-change-sender';
import { getOpenQuestionChoices, listNames, listPackages, listedNameCount } from './question-choices';
import { QuestionDraft, filledPackages, saveAnswersFromQuestion, tickedLibraries } from './question-draft';

export interface AnswerSubmissionInput {
  api: SbomApiService;
  sbomChangeSender: SbomChangeSender;
  project: string;
  packageName: string;
  manufacturer: ManufacturerResponse | null;
  readers: readonly ProjectLockFileParser[];
  sameAnswerFor?: readonly OpenQuestion[];
  onLicenseCreated: (license: ProjectLicense) => void;
  onManufacturerSaved: (manufacturer: ManufacturerResponse) => void;
}

export interface SentAnswerResult {
  reply: SaveAnswersResponse | null;
  savedText: string;
  undo: (() => Observable<SaveAnswersResponse | null>) | null;
}

export function findLockFileReaderForFileName(readers: readonly ProjectLockFileParser[], fileName: string, packageName: string): ProjectLockFileParser | undefined {
  const sameName = readers.filter(({ file_pattern }) => file_pattern.toLowerCase() === fileName.trim().toLowerCase());
  return sameName.find(({ pname }) => pname === packageName) ?? sameName.find(({ pname }) => !pname);
}

export function submitQuestionAnswer(input: AnswerSubmissionInput, question: OpenQuestion, draft: QuestionDraft): Observable<SentAnswerResult> {
  switch (draft.choice) {
    case 'manufacturer':
      return saveCompany(input, { name: draft.company.trim(), contact: draft.contact.trim(), security_contact: draft.securityContact.trim() });
    case 'own_license':
      return createLicense(input, draft).pipe(
        switchMap((license) => sendAnswers(input, question, { ...draft, choice: 'license', license: license.license_ref })),
        map((sent) => ({ ...sent, savedText: draft.licenseName.trim() })),
      );
    case 'upload_sbom':
      return input.sbomChangeSender
        .uploadContents({ file: draft.file!, package: question.package, question: question.question ?? '' })
        .pipe(map((reply) => buildSavedAnswerResult(input.sbomChangeSender, reply, draft.file!.name)));
    case 'choose_columns':
    case 'upload_reader':
      return saveReader(input, draft);
    default:
      return sendAnswers(input, question, draft);
  }
}

function sendAnswers(input: AnswerSubmissionInput, question: OpenQuestion, draft: QuestionDraft): Observable<SentAnswerResult> {
  const others = draft.otherReleases.length ? { other_release_ids: draft.otherReleases } : {};
  return input.sbomChangeSender
    .saveAnswers({ answers: saveAnswersFromQuestion(question, draft, input.sameAnswerFor), ...others })
    .pipe(map((reply) => buildSavedAnswerResult(input.sbomChangeSender, reply, savedText(question, draft, input.sameAnswerFor))));
}

export function buildSavedAnswerResult(sbomChangeSender: SbomChangeSender, reply: SaveAnswersResponse, savedText: string): SentAnswerResult {
  return { reply, savedText, undo: () => sbomChangeSender.undoAnswers(reply.answer_group_id) };
}

function acceptDeletedAfterLostReply(deleteReader: () => Observable<null>): () => Observable<null> {
  let isReplyLost = false;
  return () => defer(deleteReader).pipe(catchError((error: unknown) => {
    if (isReplyLost && error instanceof ApiError && error.status === 404) return of(null);
    isReplyLost ||= error instanceof ApiError && error.isReplyLost;
    return throwError(() => error);
  }));
}

function savedText(question: OpenQuestion, draft: QuestionDraft, sameAnswerFor: readonly OpenQuestion[] = [question]): string {
  if (draft.choice === 'license') return draft.license;
  if (draft.choice === 'creator') return draft.creatorName.trim();
  if (draft.choice === 'version') return draft.version.trim();
  if (draft.choice === 'packages') return listPackages(filledPackages(draft.packages)) || 'No packages';
  if (draft.choice === 'libraries') return listNames(tickedLibraries(sameAnswerFor, draft));
  const choices = getOpenQuestionChoices(question, listedNameCount);
  return choices.find(({ choice }) => choice === draft.choice)?.label ?? 'Answer';
}

function createLicense(input: AnswerSubmissionInput, draft: QuestionDraft): Observable<ProjectLicense> {
  const known = input.manufacturer?.name;
  const company = known || draft.company.trim();
  const named: Observable<unknown> = known ? of(null) : saveCompany(input, { name: company });
  const name = draft.licenseName.trim();
  return named.pipe(
    switchMap(() => input.api.createCustomLicense(input.project, { license_ref: buildLicenseReference(company, name), name, text: draft.licenseText })),
    tap((license) => input.onLicenseCreated(license)),
  );
}

function saveCompany(input: AnswerSubmissionInput, typed: ManufacturerRequest): Observable<SentAnswerResult> {
  const { api, project, manufacturer, onManufacturerSaved } = input;
  const changes = Object.fromEntries(Object.entries(typed).filter(([, text]) => text));
  const before = Object.fromEntries(Object.keys(changes).map((field) => [field, manufacturer?.[field as keyof ManufacturerRequest] ?? null]));
  return api.saveManufacturer(project, changes).pipe(
    tap(onManufacturerSaved),
    map(() => ({
      reply: null,
      savedText: typed.name ?? '',
      undo: () => api.saveManufacturer(project, before).pipe(tap(onManufacturerSaved), map(() => null)),
    })),
  );
}

function saveReader({ api, project, packageName, readers }: AnswerSubmissionInput, draft: QuestionDraft): Observable<SentAnswerResult> {
  const pattern = draft.filePattern.trim();
  const isUpload = draft.choice === 'upload_reader';
  const content: Observable<Pick<ChangeLockFileParserRequest, 'wasm' | 'settings'>> = isUpload ? from(readProgramAsBase64(draft.file!)).pipe(map((wasm) => ({ wasm }))) : of({ settings: draft.columns! });
  const changed = readers.find(({ id }) => id === draft.changedReader);
  return content.pipe(
    switchMap((fields) => {
      if (changed) return api.updateLockFileParser(project, changed.id, fields);
      const name = isUpload ? draft.file!.name : `Columns of ${pattern}`;
      return api.createLockFileParser(project, { name, file_pattern: pattern, pname: draft.onlyInPackage ? packageName : null, ...fields });
    }),
    map(({ id }) => {
      const { settings } = changed ?? {};
      const undoChange = settings ? () => api.updateLockFileParser(project, id, { settings }).pipe(map(() => null)) : null;
      const deleteReader = () => api.deleteLockFileParser(project, id).pipe(map(() => null));
      return { reply: null, savedText: pattern, undo: changed ? undoChange : acceptDeletedAfterLostReply(deleteReader) };
    }),
  );
}
