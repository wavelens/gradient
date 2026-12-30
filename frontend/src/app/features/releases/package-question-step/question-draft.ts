/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { AnswerPackage, AnswerRequest, ManufacturerResponse, OpenQuestion, SuggestedAnswer, TextLockReadSettings } from '@core/models';
import { MANAGED_ITEM_DISABLED_REASON } from '@shared/access/managed-disable.directive';
import { maxProgramBytes } from '@shared/forms/read-program-as-base64';
import { getColumnSaveError } from '@shared/lock-file-column-meaning-chooser/lock-file-table';
import { isEmailOrWebAddress } from '@shared/forms/validators';
import { packageFieldLabels } from '../release-sbom-page/answer-package-descriptions';
import type { OpenQuestionWithNonSpdxNamesAndSameShortPaths } from '../release-sbom-page/open-sbom-questions-by-kind';
import { type AuthorNameAndAddress, splitAuthorText } from './author-text';
import { getFieldFormatError } from './package-field-format';
import { choiceOfSuggestion, formatFoundInText, getFirstSuggestedLibraryNames, getInitialCheckedLibraries, getOpenQuestionChoices, listPackages, parseSuggestedPackages } from './question-choices';

export const maxUploadBytes = 7 * 1024 * 1024;
export const maxAnswersPerRequest = 1000;

export type ChoiceId =
  | ''
  | `suggestion:${number}`
  | 'manufacturer'
  | 'license'
  | 'own_license'
  | 'creator'
  | 'version'
  | 'no_version'
  | 'choose_columns'
  | 'upload_reader'
  | 'upload_sbom'
  | 'lists_no_packages'
  | 'unread_lines_are_no_packages'
  | 'use_lock_file'
  | 'packages'
  | 'no_packages'
  | 'no_other_packages'
  | 'package_of'
  | 'libraries'
  | 'no_libraries';

export interface AnswerPackageDraft extends AnswerPackage {
  typedLicense?: string;
  typedAuthor?: AuthorNameAndAddress;
}

interface PackageValueLine {
  name: string;
  values: string;
}

export interface QuestionDraft {
  choice: ChoiceId;
  license: string;
  typedLicense: string;
  licenseText: string;
  licenseName: string;
  company: string;
  creatorName: string;
  contact: string;
  securityContact: string;
  version: string;
  reason: string;
  packages: AnswerPackageDraft[];
  otherPackage: string;
  file: File | null;
  filePattern: string;
  onlyInPackage: boolean;
  changedReader: string;
  columns: TextLockReadSettings | null;
  checkedLibraryNames: string[];
  manualPackageTicks: Record<string, boolean>;
  otherReleases: string[];
}

function getInitialChoiceIdFromFirstSuggestion(question: OpenQuestion): ChoiceId | undefined {
  const [suggestion] = question.suggestions;
  if (question.kind.type === 'static_libraries_linked') return suggestion && !getFirstSuggestedLibraryNames(question).length ? 'no_libraries' : 'libraries';
  return suggestion && !question.suggestions_differ ? (choiceOfSuggestion(question, suggestion) ?? 'suggestion:0') : undefined;
}

export function createInitialValuesFromFirstSuggestion(question: OpenQuestion, offered = getOpenQuestionChoices(question)): QuestionDraft {
  const suggested = getInitialChoiceIdFromFirstSuggestion(question);
  const choices = offered.map(({ choice }) => choice);
  const only = choices.length === 1 ? choices[0] : '';
  return {
    choice: suggested && choices.includes(suggested) ? suggested : only,
    license: '',
    typedLicense: '',
    licenseText: '',
    licenseName: '',
    company: '',
    creatorName: '',
    contact: '',
    securityContact: '',
    version: '',
    reason: '',
    packages: [],
    otherPackage: '',
    file: null,
    filePattern: question.file?.split('/').pop() ?? '',
    onlyInPackage: false,
    changedReader: '',
    columns: null,
    checkedLibraryNames: getInitialCheckedLibraries([question]),
    manualPackageTicks: {},
    otherReleases: [],
  };
}

function readSuggestion(question: OpenQuestion, suggestion: SuggestedAnswer): unknown {
  const { field } = question;
  const { value } = suggestion;
  if (field === 'version') return value === 'null' ? null : value;
  if (!['creator', 'contents', 'added_packages'].includes(field) || !/^[[{]/.test(value)) return value;
  try {
    return JSON.parse(value);
  } catch {
    return value;
  }
}

export function draftPackages(packages: readonly AnswerPackage[]): AnswerPackageDraft[] {
  return packages.map((entry) => ({ ...entry, typedLicense: entry.license ?? '' }));
}

export function filledPackages(packages: readonly AnswerPackageDraft[]): AnswerPackage[] {
  return packages
    .map(({ typedLicense: _typedLicense, typedAuthor: _typedAuthor, ...entry }) => ({ ...entry, name: entry.name.trim(), version: entry.version.trim() }))
    .filter(({ name, version }) => name || version);
}

export function collectUniqueLibraryNames(questions: readonly OpenQuestion[]): string[] {
  return [...new Set(questions.flatMap(({ kind }) => (kind.type === 'static_libraries_linked' ? kind.libraries : [])))].sort();
}

export function tickedLibraries(questions: readonly OpenQuestion[], draft: QuestionDraft): string[] {
  return collectUniqueLibraryNames(questions).filter((library) => draft.checkedLibraryNames.includes(library));
}

function answerValue(question: OpenQuestion, draft: QuestionDraft): unknown {
  switch (draft.choice) {
    case 'license':
      return draft.license;
    case 'creator':
      return { name: draft.creatorName.trim(), email_or_url: draft.contact.trim() };
    case 'version':
      return draft.version.trim();
    case 'no_version':
      return null;
    case 'packages': {
      const packages = filledPackages(draft.packages);
      return question.field === 'added_packages' ? packages : { packages };
    }
    case 'no_packages':
      return [];
    case 'package_of':
      return { package: draft.otherPackage };
    case 'libraries':
      return { libraries: tickedLibraries([question], draft) };
    case 'no_libraries':
      return { libraries: [] };
    default: {
      const suggestion = question.suggestions[Number(draft.choice.split(':')[1])];
      return suggestion ? readSuggestion(question, suggestion) : draft.choice;
    }
  }
}

export function uncheckedPackageIds(question: OpenQuestionWithNonSpdxNamesAndSameShortPaths, draft: QuestionDraft): string[] {
  const license = answerValue(question, draft);
  const hasOtherLicense = (id: string) => !!license && (question.other_package_licenses_by_id?.[id] ?? license) !== license;
  return question.same_license_file.filter((id) => !(draft.manualPackageTicks[id] ?? !hasOtherLicense(id)));
}

export function saveAnswersFromQuestion(question: OpenQuestionWithNonSpdxNamesAndSameShortPaths, draft: QuestionDraft, sameAnswerFor?: readonly OpenQuestion[]): AnswerRequest[] {
  const unchecked = uncheckedPackageIds(question, draft);
  const sameLicense = question.same_license_file.filter((id) => !unchecked.includes(id));
  const places = sameAnswerFor ?? [question.package, ...sameLicense].map((id) => ({ ...question, package: id }));
  const reason = draft.choice === 'lists_no_packages' ? { reason: draft.reason.trim() } : {};
  return places.map((place) => ({ package: place.package, field: place.field, question: place.question, value: answerValue(place, draft), ...reason }));
}

export function canAcceptFirstAnswer(question: OpenQuestion): boolean {
  if (question.suggestions_differ) return false;
  if (question.kind.type === 'static_libraries_linked') {
    const suggested = getFirstSuggestedLibraryNames(question).sort();
    return [getInitialCheckedLibraries([question]), collectUniqueLibraryNames([question])].every((names) => JSON.stringify(names) === JSON.stringify(suggested));
  }
  return !getSaveError(question, createInitialValuesFromFirstSuggestion(question));
}

export function questionsForAcceptRequest<T extends OpenQuestion>(questions: readonly T[]): T[] {
  return questions.filter(canAcceptFirstAnswer).slice(0, maxAnswersPerRequest);
}

function packageValueLines(packages: readonly AnswerPackage[]): PackageValueLine[] {
  const { license, creator, purl, cpe, source_url: source } = packageFieldLabels;
  const lines = packages.map((entry) => {
    const values = [[license, entry.license], [creator, entry.author], [purl, entry.purl], [cpe, entry.cpe], [source, entry.source]];
    return { name: listPackages([entry]), values: values.flatMap(([label, value]) => (value ? `${label}: ${value}` : [])).join(' · ') };
  });
  return lines.some(({ values }) => values) ? lines : [];
}

export function defaultAnswerWithSource(question: OpenQuestion): { answer: string; foundIn: string; packageLines: PackageValueLine[] } {
  const draft = createInitialValuesFromFirstSuggestion(question);
  if (draft.choice === 'libraries') {
    const [suggestion] = question.suggestions;
    return { answer: tickedLibraries([question], draft).join(', '), foundIn: suggestion ? formatFoundInText(suggestion) : '', packageLines: [] };
  }
  const { label = '', explanation = '' } = getOpenQuestionChoices(question).find(({ choice }) => choice === draft.choice) ?? {};
  const packageLines = draft.choice === 'suggestion:0' ? packageValueLines(parseSuggestedPackages(question.suggestions[0])) : [];
  return { answer: label, foundIn: explanation, packageLines };
}

export function getContactError(contact: string): string | null {
  return isEmailOrWebAddress(contact.trim()) ? null : 'Enter a website or an email address';
}

export function getManualPackageError(drafts: readonly AnswerPackageDraft[]): string | null {
  const packages = filledPackages(drafts);
  if (packages.some(({ name }) => !name)) return 'Enter the name of each package';
  const unknown = drafts.find(({ license, typedLicense }) => typedLicense?.trim() && !license);
  if (unknown) return `Enter a known license for ${unknown.name.trim() || 'each package'}`;
  const withoutAddress = drafts.find(({ author, typedAuthor }) => author && getContactError((typedAuthor ?? splitAuthorText(author)).address));
  if (withoutAddress) return `Enter a website or an email address for the creator of ${withoutAddress.name.trim() || 'each package'}`;
  return packages.map(({ purl, cpe }) => getFieldFormatError('purl', purl) ?? getFieldFormatError('cpe', cpe)).find(Boolean) ?? null;
}

export function getSaveError(question: OpenQuestion, draft: QuestionDraft, manufacturer: ManufacturerResponse | null = null): string | null {
  switch (draft.choice) {
    case '':
      return 'Choose an answer';
    case 'manufacturer':
      if (manufacturer?.managed) return MANAGED_ITEM_DISABLED_REASON;
      if (!draft.company.trim()) return 'Enter the name of the company';
      return getContactError(draft.contact) ?? (draft.securityContact.trim() ? getContactError(draft.securityContact) : null);
    case 'license':
      return draft.license ? null : 'Enter a license';
    case 'own_license':
      if (!manufacturer?.name && manufacturer?.managed) return MANAGED_ITEM_DISABLED_REASON;
      if (!manufacturer?.name && !draft.company.trim()) return 'Enter the name of your company';
      if (!draft.licenseName.trim()) return 'Enter a name for the license';
      return draft.licenseText.trim() ? null : 'Paste the text of the license';
    case 'creator':
      if (!draft.creatorName.trim()) return 'Enter a name';
      return getContactError(draft.contact);
    case 'version':
      if (!draft.version.trim()) return question.field === 'version' ? 'Enter a version' : 'Enter a value';
      return getFieldFormatError(question.field, draft.version);
    case 'lists_no_packages':
      return draft.reason.trim() ? null : 'Enter a reason';
    case 'packages': {
      if (question.kind.type === 'added_packages_need_review' && !draft.packages.length) return null;
      const packages = filledPackages(draft.packages);
      return packages.length ? getManualPackageError(draft.packages) : 'Enter a package';
    }
    case 'package_of':
      return draft.otherPackage ? null : 'Choose a package';
    case 'libraries':
      return draft.checkedLibraryNames.length ? null : 'Choose a library or None of these';
    case 'choose_columns':
      if (!draft.filePattern.trim()) return 'Enter a file name';
      return draft.columns ? getColumnSaveError(draft.columns) : 'The file is not read yet';
    case 'upload_reader':
      if (!draft.filePattern.trim()) return 'Enter a file name';
      if (!draft.file) return 'Choose a file';
      return draft.file.size > maxProgramBytes ? 'The file is larger than 10 MiB' : null;
    case 'upload_sbom':
      if (!draft.file) return 'Choose a file';
      return draft.file.size > maxUploadBytes ? 'The file is larger than 7 MiB' : null;
    default:
      return null;
  }
}
