/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { AnswerPackage, AnswerScope, HistoryAnswer, OpenQuestion, OpenQuestionKind, PackageField, ReleaseSbomResponse, SbomPackageDetails } from '@core/models';
import { getOpenQuestionChoices } from '../../package-question-step/question-choices';
import { type ChoiceId, type QuestionDraft, createInitialValuesFromFirstSuggestion, draftPackages, saveAnswersFromQuestion } from '../../package-question-step/question-draft';
import { packageFieldLabels } from '../answer-package-descriptions';
import { earlierAnswer, fillSameFilePathsForOpenQuestions, productPackageId, questionHeading } from '../open-sbom-questions-by-kind';
import { listEditableValues } from './editable-package-values';

export interface ValueChangeQuestion {
  question: OpenQuestion;
  heading: string;
  draft: QuestionDraft;
  savedValue: string;
}

export interface UnsavedValueDraft {
  draft: QuestionDraft;
  savedValueAtFirstInput: string;
}

export const savedValueChangedText = 'The saved value changed while the form was open. Save to replace it with the new input.';

const questionKindOfField: Partial<Record<PackageField, OpenQuestionKind>> = {
  license: { type: 'missing_license' },
  declared_license: { type: 'missing_license' },
  creator: { type: 'missing_creator' },
  version: { type: 'missing_version' },
};

function buildFieldQuestion(id: string, field: PackageField, releaseScope: AnswerScope): OpenQuestion {
  return {
    package: id,
    kind: questionKindOfField[field] ?? { type: 'corrected_source_differs' },
    field,
    question: null,
    file: null,
    has_lock_file: false,
    suggestions: [],
    suggestions_differ: false,
    other_package_ids: [],
    same_license_file: [],
    missing_dependency_names: [],
    release_scope: releaseScope,
  };
}

function toSortedJson(value: unknown): string {
  return JSON.stringify(value, (_key, entry: unknown) =>
    (entry && typeof entry === 'object' && !Array.isArray(entry) ? Object.fromEntries(Object.entries(entry).sort(([a], [b]) => (a < b ? -1 : 1))) : entry));
}

export function serializeAnswer(question: OpenQuestion, draft: QuestionDraft): string {
  const [{ value, reason }] = saveAnswersFromQuestion(question, draft);
  return toSortedJson([value, reason ?? '']);
}

function readSavedContents({ kind }: OpenQuestion, { value: summary, full_typed_value: value }: HistoryAnswer): Partial<QuestionDraft> {
  if (summary.type === 'uploaded_sbom') return { choice: 'upload_sbom' };
  if (typeof value === 'string') return { choice: value as ChoiceId };
  const { packages, package: otherPackage, libraries } = (value ?? {}) as { packages?: AnswerPackage[]; package?: string; libraries?: string[] };
  if (packages) return { choice: 'packages', packages: draftPackages(packages) };
  if (otherPackage) return { choice: 'package_of', otherPackage };
  if (libraries && kind.type === 'static_libraries_linked') return { choice: libraries.length ? 'libraries' : 'no_libraries', checkedLibraryNames: libraries };
  return {};
}

function buildContentsChange(asked: OpenQuestion, answer: HistoryAnswer): Pick<ValueChangeQuestion, 'question' | 'draft'> {
  const saved = { ...readSavedContents(asked, answer), reason: answer.reason ?? '' };
  const isOffered = getOpenQuestionChoices(asked).some(({ choice }) => choice === saved.choice);
  if (isOffered) return { question: asked, draft: { ...createInitialValuesFromFirstSuggestion(asked), ...saved } };
  const value = answer.full_typed_value;
  const suggestions = value && typeof value === 'object' ? [{ value: JSON.stringify(value), found_in: earlierAnswer, invalid_spdx_expression: false }] : [];
  const question = { ...asked, suggestions };
  return { question, draft: createInitialValuesFromFirstSuggestion(question) };
}

function buildFieldDraft(question: OpenQuestion, details: SbomPackageDetails): QuestionDraft {
  const { field } = question;
  const empty = createInitialValuesFromFirstSuggestion(question);
  switch (field) {
    case 'license':
    case 'declared_license': {
      const license = field === 'license' ? details.license?.value : details.declared_license;
      return license ? { ...empty, choice: 'license', license, typedLicense: license } : empty;
    }
    case 'creator':
      return { ...empty, creatorName: details.creator?.name ?? '', contact: details.creator?.email_or_url ?? '' };
    case 'version': {
      const isWithoutVersion = details.answers.some(({ field: answered, value }) => answered === 'version' && value.type === 'no_version');
      if (details.version) return { ...empty, choice: 'version', version: details.version.value };
      return isWithoutVersion ? { ...empty, choice: 'no_version' } : empty;
    }
    case 'name':
      return { ...empty, version: details.name.value };
    case 'purl':
    case 'cpe':
    case 'source_url':
      return { ...empty, version: details[field] ?? '' };
    default:
      return empty;
  }
}

export function buildValueChangeQuestion(details: SbomPackageDetails, field: PackageField, place: string | null, nameOf: (id: string) => string): ValueChangeQuestion {
  const answer = details.answers.find((other) => field === 'contents' && other.field === field && (other.question ?? null) === place);
  if (answer?.displayed_question) {
    const savedValue = toSortedJson([answer.full_typed_value ?? answer.value, answer.reason ?? '']);
    const displayed = details.answers.flatMap(({ displayed_question: other }) => other ?? []);
    const asked = fillSameFilePathsForOpenQuestions(displayed)[displayed.indexOf(answer.displayed_question)];
    return { ...buildContentsChange(asked, answer), heading: questionHeading(asked, nameOf), savedValue };
  }
  const question = buildFieldQuestion(details.id, field, details.release_scope);
  const heading = question.kind.type === 'corrected_source_differs' ? `${packageFieldLabels[field]} of ${nameOf(details.id)}` : questionHeading(question, nameOf);
  const draft = buildFieldDraft(question, details);
  return { question, heading, draft, savedValue: serializeAnswer(question, draft) };
}

export function findNewestValue(details: SbomPackageDetails, { field, question: asked }: OpenQuestion, nameOf: (id: string) => string): ValueChangeQuestion | null {
  if (field !== 'contents') return listEditableValues(details).some((value) => value.field === field) ? buildValueChangeQuestion(details, field, null, nameOf) : null;
  const answer = details.answers.find(({ displayed_question: displayed }) => displayed?.question === asked);
  return answer ? buildValueChangeQuestion(details, field, answer.question ?? null, nameOf) : null;
}

export function buildUnansweredValueChangeQuestion(question: OpenQuestion, nameOf: (id: string) => string): ValueChangeQuestion {
  return { question, heading: questionHeading(question, nameOf), draft: createInitialValuesFromFirstSuggestion(question), savedValue: '' };
}

export function buildLicenseChangeQuestion({ product_license: license, release_scope: scope }: Pick<ReleaseSbomResponse, 'product_license' | 'release_scope'>, nameOf: (id: string) => string): ValueChangeQuestion {
  const question = buildFieldQuestion(productPackageId, 'license', scope);
  const empty = createInitialValuesFromFirstSuggestion(question);
  const draft: QuestionDraft = license ? { ...empty, choice: 'license', license, typedLicense: license } : empty;
  return { question, heading: questionHeading(question, nameOf), draft, savedValue: serializeAnswer(question, draft) };
}
