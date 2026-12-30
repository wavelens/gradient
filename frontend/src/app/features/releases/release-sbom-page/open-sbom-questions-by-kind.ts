/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { LicenseLookupAnswer, OpenQuestion, ReleaseSbomResponse, SuggestedAnswer } from '@core/models';
import { toDisplayFilePath } from '@shared/text';

export const productPackageId = 'product';
export const earlierAnswer = 'earlier answer';

export type PublicPackageValues = Pick<LicenseLookupAnswer, 'license' | 'creator' | 'creator_repository'>;
export type PublicPackageField = 'license' | 'creator';

export type OpenQuestionId = Pick<OpenQuestion, 'package' | 'field' | 'question'>;

export interface OpenQuestionWithNonSpdxNamesAndSameShortPaths extends OpenQuestion {
  non_spdx_license_names?: SuggestedAnswer[];
  same_display_paths?: string[];
  other_package_licenses_by_id?: Record<string, string>;
}

const groupHeadings = {
  manufacturer: 'Manufacturer',
  product_license: 'Product license',
  missing_license: 'Missing license',
  missing_creator: 'Missing creator',
  unknown_contents: 'Unknown contents',
  source_unavailable: 'Source not available',
  checksum_unavailable: 'Checksum missing',
  added_packages_need_review: 'Added packages to check',
  corrected_source_differs: 'Corrected values to check',
  missing_version: 'Missing version',
  static_libraries_linked: 'Libraries inside programs',
  required_software_not_delivered: 'Software not delivered',
} as const;

export type OpenQuestionGroupKind = keyof typeof groupHeadings;

export interface OpenQuestionGroup {
  kind: OpenQuestionGroupKind;
  heading: string;
  questions: OpenQuestionWithNonSpdxNamesAndSameShortPaths[];
}

export function getQuestionGroupKind({ kind, package: id }: OpenQuestion): OpenQuestionGroupKind {
  switch (kind.type) {
    case 'missing_license':
      return id === productPackageId ? 'product_license' : 'missing_license';
    case 'unknown_lock_file':
    case 'failed_lock_file':
    case 'lock_file_too_large':
    case 'subfolder_lock_file_lists_program':
    case 'program_without_package_list':
    case 'remaining_source_folder_files':
      return 'unknown_contents';
    default:
      return kind.type;
  }
}

export function groupOpenQuestionsByKind(questions: readonly OpenQuestion[]): OpenQuestionGroup[] {
  const kinds = Object.keys(groupHeadings) as OpenQuestionGroupKind[];
  const groups = new Map(kinds.map((kind) => [kind, { kind, heading: groupHeadings[kind], questions: [] as OpenQuestionWithNonSpdxNamesAndSameShortPaths[] }]));
  for (const question of questions) groups.get(getQuestionGroupKind(question))?.questions.push(question);
  return [...groups.values()].filter((group) => group.questions.length);
}

export function removeCollapsedKind(kinds: ReadonlySet<OpenQuestionGroupKind>, kind: OpenQuestionGroupKind | undefined): ReadonlySet<OpenQuestionGroupKind> {
  return kind && kinds.has(kind) ? new Set([...kinds].filter((other) => other !== kind)) : kinds;
}

export const multiPackageAnswerKinds: ReadonlySet<OpenQuestionGroupKind> = new Set([
  'missing_license', 'missing_creator', 'unknown_contents', 'source_unavailable', 'missing_version', 'static_libraries_linked',
]);

export const groupAnswerNouns: Partial<Record<OpenQuestionGroupKind, string>> = {
  missing_license: 'license',
  missing_creator: 'creator',
  missing_version: 'version',
  static_libraries_linked: 'library list',
};

export function packageAnswerHeading(kind: OpenQuestionGroupKind, questions: readonly OpenQuestion[]): string {
  const count = (items: number, noun: string) => (items === 1 ? `1 ${noun}` : `${items} ${noun}s`);
  const packages = count(new Set(questions.map(({ package: id }) => id)).size, 'package');
  switch (kind) {
    case 'missing_license':
      return `License of ${packages}`;
    case 'missing_creator':
      return `Creator of ${packages}`;
    case 'missing_version':
      return `Version of ${packages}`;
    case 'static_libraries_linked':
      return `Libraries inside ${packages}`;
    default:
      return `Contents of ${questions.every(({ file }) => file) ? count(questions.length, 'file') : packages}`;
  }
}

function shortenPathToThreeParts(path: string): string {
  const parts = toDisplayFilePath(path).split('/').slice(/^[^/!]+\//.test(path) ? 1 : 0);
  return parts.length > 3 ? `…/${parts.slice(-3).join('/')}` : parts.join('/');
}

export function shortenFilePathForRow(path: string, otherPaths?: readonly string[]): string {
  return toDisplayFilePath(path, otherPaths, shortenPathToThreeParts);
}

export function fillSameFilePathsForOpenQuestions(questions: readonly OpenQuestion[]): OpenQuestionWithNonSpdxNamesAndSameShortPaths[] {
  const rowKey = ({ package: id, file }: OpenQuestion) => JSON.stringify([id, shortenPathToThreeParts(file ?? '')]);
  const pathsByRow = new Map<string, Set<string>>();
  for (const question of questions) {
    if (question.file) pathsByRow.set(rowKey(question), (pathsByRow.get(rowKey(question)) ?? new Set()).add(question.file));
  }
  return questions.map((question) => {
    const paths = question.file ? pathsByRow.get(rowKey(question))! : new Set<string>();
    return paths.size > 1 ? { ...question, same_display_paths: [...paths] } : question;
  });
}

export function moveLicenseNameToField(question: OpenQuestion): OpenQuestionWithNonSpdxNamesAndSameShortPaths {
  const names = question.suggestions.filter(({ invalid_spdx_expression: isText }) => isText);
  return names.length ? { ...question, suggestions: question.suggestions.filter(({ invalid_spdx_expression: isText }) => !isText), non_spdx_license_names: names } : question;
}

export function getPublicPackageField({ kind, field, suggestions, package: id }: OpenQuestion): PublicPackageField | null {
  if (suggestions.length || id === productPackageId) return null;
  if (kind.type === 'missing_creator') return 'creator';
  return kind.type === 'missing_license' && field === 'license' ? 'license' : null;
}

export function addFoundLicenseAndCreatorSuggestions(
  questions: readonly OpenQuestionWithNonSpdxNamesAndSameShortPaths[], found: ReadonlyMap<string, PublicPackageValues>, lookupHost: string,
): OpenQuestionWithNonSpdxNamesAndSameShortPaths[] {
  const foundValueOf = (question: OpenQuestion) => {
    const field = getPublicPackageField(question);
    return field && found.get(question.package)?.[field];
  };
  const licensesById = new Map(questions.filter((question) => getPublicPackageField(question) === 'license').flatMap((question) => {
    const license = foundValueOf(question);
    return license ? [question.package, ...question.other_package_ids].map((id) => [id, license] as const) : [];
  }));
  return questions.map((question) => {
    const value = foundValueOf(question);
    const repository = getPublicPackageField(question) === 'creator' ? found.get(question.package)?.creator_repository : null;
    const foundIn = repository ? `${lookupHost}, source repository ${repository}` : lookupHost;
    const others = question.same_license_file.flatMap((id) => (licensesById.has(id) ? [[id, licensesById.get(id)!]] : []));
    if (!value && !others.length) return question;
    return {
      ...question,
      ...(value && { suggestions: [{ value, found_in: foundIn, invalid_spdx_expression: false }], suggestions_differ: !!question.non_spdx_license_names }),
      ...(others.length && { other_package_licenses_by_id: Object.fromEntries(others) }),
    };
  });
}

export function isLockFileReadingRestarted({ packages_being_read: isBeingRead }: ReleaseSbomResponse, { kind }: OpenQuestion): boolean {
  return isBeingRead && ['unknown_lock_file', 'failed_lock_file'].includes(kind.type);
}

export function questionRowSecondLine({
  kind, field, file, suggestions, suggestions_differ: isDifferent, other_package_ids: others, non_spdx_license_names: licenseNames, same_display_paths: samePaths,
}: OpenQuestionWithNonSpdxNamesAndSameShortPaths): string {
  const [suggestion] = suggestions;
  if (kind.type === 'remaining_source_folder_files') {
    const paths = [...kind.lock_file_paths, ...kind.program_paths];
    return kind.lock_files + kind.programs === 1 && paths.length ? shortenFilePathForRow(paths[0]) : '';
  }
  if (kind.type === 'static_libraries_linked') return 'Static libraries that the build had available';
  if (kind.type === 'failed_lock_file') return `${file ? shortenFilePathForRow(file, samePaths) : 'File'}, not fully read`;
  if (file && kind.type !== 'missing_license') return shortenFilePathForRow(file, samePaths) + (others.length ? `, in ${others.length + 1} packages` : '');
  return suggestion && field !== 'contents' && !/^([[{]|null$)/.test(suggestion.value) ? (isDifferent ? 'Different suggestions' : `Suggestion: ${suggestion.value}`) : (licenseNames?.[0].value ?? '');
}

export function getQuestionKey({ package: id, field, question }: OpenQuestionId): string {
  return JSON.stringify([id, field, question ?? '']);
}

export function readPackageIdFromQuestionKey(key: string): string {
  return (JSON.parse(key) as string[])[0];
}

export function questionHeading(question: OpenQuestionWithNonSpdxNamesAndSameShortPaths, nameOf: (packageId: string) => string): string {
  const name = nameOf(question.package);
  const file = toDisplayFilePath(question.file ?? '').split('/').pop() || name;
  switch (question.kind.type) {
    case 'manufacturer':
      return 'Manufacturer';
    case 'missing_license':
      if (question.package === productPackageId) return 'Product license';
      return question.field === 'declared_license' ? `License declared by ${name}` : `License of ${name}`;
    case 'missing_creator':
      return `Creator of ${name}`;
    case 'subfolder_lock_file_lists_program':
      return `Packages of ${name} in ${question.file ? shortenFilePathForRow(question.file, question.same_display_paths) : file}`;
    case 'remaining_source_folder_files':
      return `Other contents of ${name}`;
    case 'static_libraries_linked':
      return `Libraries inside ${name}`;
    case 'checksum_unavailable':
      return `Missing checksum of ${name}`;
    case 'required_software_not_delivered':
      return question.package === productPackageId ? 'Required software not delivered' : `Required software not delivered with ${name}`;
    case 'missing_version':
      return `Version of ${name}`;
    case 'corrected_source_differs':
      return `Corrected value of ${name}`;
    case 'added_packages_need_review':
      return `Added packages of ${name}`;
    default:
      return `Contents of ${file}`;
  }
}
