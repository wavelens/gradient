/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { AnswerPackage, OpenQuestion, SbomPreview, SuggestedAnswer } from '@core/models';
import { plural, toDisplayFilePath } from '@shared/text';
import { earlierAnswer, productPackageId } from '../release-sbom-page/open-sbom-questions-by-kind';
import type { ChoiceId } from './question-draft';

export interface QuestionChoice {
  choice: ChoiceId;
  label: string;
  explanation: string;
}

export const listedNameCount = 3;
const imageFile = /\.(erofs|ext4|img|iso|qcow2|raw|squashfs|vdi|vhd|vhdx|vmdk)(\.(gz|xz|zst|bz2|lz4))?$/i;

const contentsChoices = {
  use_lock_file: ['Use the lock file next to it', 'It lists what is inside this program'],
  package_of: ['Contains the packages of another package', 'For an image built from a package of this release'],
  choose_columns: ['Choose the columns', 'For files with one package per line'],
  upload_reader: ['Upload a reader', 'A small WebAssembly program, for any other format'],
  upload_sbom: ['Upload an SBOM', 'CycloneDX or SPDX, for example from the supplier'],
  packages: ['Type the packages', ''],
  unread_lines_are_no_packages: ['These lines are no packages', ''],
  lists_no_packages: ['It lists no packages', ''],
  no_other_packages: ['No other packages', 'It is one piece of software'],
} satisfies Partial<Record<ChoiceId, [label: string, explanation: string]>>;

function contentsChoice(choice: keyof typeof contentsChoices): QuestionChoice {
  const [label, explanation] = contentsChoices[choice];
  return { choice, label, explanation };
}

const ignoreLockFile: QuestionChoice = { choice: 'no_other_packages', label: 'Ignore the lock file', explanation: 'It belongs to something you do not deliver' };

export function parseSuggestedPackages({ value }: SuggestedAnswer): AnswerPackage[] {
  if (!/^[[{]/.test(value)) return [];
  try {
    const parsed = JSON.parse(value) as AnswerPackage[] | { packages?: AnswerPackage[] };
    return Array.isArray(parsed) ? parsed : (parsed.packages ?? []);
  } catch {
    return [];
  }
}

export function getFirstSuggestedLibraryNames({ suggestions: [suggestion] }: OpenQuestion): string[] {
  return suggestion?.value.startsWith('{') ? ((JSON.parse(suggestion.value) as { libraries?: string[] }).libraries ?? []) : [];
}

export function getInitialCheckedLibraries(questions: readonly OpenQuestion[]): string[] {
  const programs = questions.flatMap((question) => {
    const { kind } = question;
    if (kind.type !== 'static_libraries_linked') return [];
    const checked = getFirstSuggestedLibraryNames(question).filter((library) => !kind.unreadable_libraries.includes(library));
    return [{ libraries: kind.libraries, checked }];
  });
  const isCheckedInEveryProgram = (library: string) => programs.every(({ libraries, checked }) => !libraries.includes(library) || checked.includes(library));
  return [...new Set(programs.flatMap(({ libraries }) => libraries))].filter(isCheckedInEveryProgram).sort();
}

export function listNames(names: readonly string[], listedCount = listedNameCount): string {
  const more = names.length - listedCount;
  const listed = more > 0 ? [...names.slice(0, listedCount), `${more} more`] : names;
  return new Intl.ListFormat('en-GB', { type: 'conjunction' }).format(listed);
}

export function formatEarlierLibraryAnswer({ kind, suggestions }: OpenQuestion): string | null {
  const earlier = suggestions.find(({ found_in: foundIn }) => foundIn === earlierAnswer);
  if (kind.type !== 'static_libraries_linked' || !earlier?.value.startsWith('{')) return null;
  const { libraries = [] } = JSON.parse(earlier.value) as { libraries?: string[] };
  return listNames([...libraries].sort(), Infinity) || 'None of these';
}

export function listPackages(packages: readonly AnswerPackage[], listedCount?: number): string {
  return listNames(packages.map(({ name, version }) => (version ? `${name} ${version}` : name)), listedCount);
}

export function formatSbomPreview({ product_name: name, product_version: version, package_count: count }: SbomPreview): string {
  return [[name, version].filter(Boolean).join(' '), plural(count, 'package')].filter(Boolean).join(', ');
}

export function choiceOfSuggestion({ field }: OpenQuestion, { value }: SuggestedAnswer): ChoiceId | null {
  if (field === 'version' && value === 'null') return 'no_version';
  if (value === 'uploaded_sbom') return 'upload_sbom';
  return field === 'contents' && value in contentsChoices ? (value as ChoiceId) : null;
}

export function formatFoundPlace({ found_in }: SuggestedAnswer, others: readonly SuggestedAnswer[] = []): string {
  const pathOf = (place: string) => place.replace(/^license file of a subfolder: /, '');
  const path = toDisplayFilePath(pathOf(found_in), others.map((other) => pathOf(other.found_in)));
  return `${pathOf(found_in) === found_in ? '' : 'a subfolder: '}${path}`;
}

function isGnuTextLicenseWithoutOnlyOrLater({ value, confidence }: SuggestedAnswer): boolean {
  return !!confidence && /^[AL]?GPL-[\d.]+-only$/.test(value);
}

export function formatFoundInText(suggestion: SuggestedAnswer, others: readonly SuggestedAnswer[] = []): string {
  const { found_in, confidence } = suggestion;
  if (found_in === earlierAnswer) return 'Your earlier answer';
  if (found_in === 'nixpkgs') return 'From nixpkgs';
  const match = confidence ? `, ${Math.round(confidence * 100)} % match` : '';
  const sameText = isGnuTextLicenseWithoutOnlyOrLater(suggestion) ? ', same text for "only" and "or later"' : '';
  return `Found in ${formatFoundPlace(suggestion, others)}${match}${sameText}`;
}

function suggestionLabel(question: OpenQuestion, suggestion: SuggestedAnswer, listedCount: number): string {
  if (question.kind.type === 'added_packages_need_review') return 'Still the same';
  if (!/^[[{]/.test(suggestion.value)) return suggestion.value;
  try {
    const { name, packages, package: other } = JSON.parse(suggestion.value) as Record<string, unknown>;
    if (typeof name === 'string') return name;
    if (Array.isArray(packages)) return listPackages(packages as AnswerPackage[], listedCount);
    if (typeof other === 'string') return `Contains the packages of ${other}`;
  } catch {
    return suggestion.value;
  }
  return suggestion.value;
}

function suggestionExplanation(question: OpenQuestion, suggestion: SuggestedAnswer): string {
  if (question.kind.type === 'added_packages_need_review') return listPackages(parseSuggestedPackages(suggestion));
  return formatFoundInText(suggestion, question.suggestions);
}

function typedChoices(question: OpenQuestion): QuestionChoice[] {
  const { kind } = question;
  const known = question.suggestions.length ? 'Another known license' : 'A known license';
  const isImage = imageFile.test(question.file ?? '');
  const reader = ['choose_columns', 'upload_reader', 'upload_sbom'] as const;
  switch (kind.type) {
    case 'manufacturer':
      return [{ choice: 'manufacturer', label: 'Company', explanation: '' }];
    case 'missing_license':
      return [
        { choice: 'license', label: question.package === productPackageId ? 'A known license' : known, explanation: '' },
        { choice: 'own_license', label: 'Your own license', explanation: 'Give it a name and paste the text' },
      ];
    case 'missing_creator':
      return [{ choice: 'creator', label: question.suggestions.length ? 'Someone else' : 'Creator', explanation: '' }];
    case 'missing_version':
      return [{ choice: 'version', label: 'Version', explanation: '' }, { choice: 'no_version', label: 'It has no version', explanation: '' }];
    case 'corrected_source_differs':
      return [{ choice: 'version', label: 'Another value', explanation: '' }];
    case 'static_libraries_linked':
      return [{ choice: 'libraries', label: 'Libraries', explanation: '' }, { choice: 'no_libraries', label: 'None of these', explanation: '' }];
    case 'added_packages_need_review':
      return [{ choice: 'packages', label: 'Change the list', explanation: '' }];
    case 'required_software_not_delivered':
      return [
        { choice: 'no_packages', label: 'No required software', explanation: 'Everything it needs is delivered with it' },
        { choice: 'packages', label: 'Add required software', explanation: 'For example a database your customers install' },
      ];
    case 'subfolder_lock_file_lists_program':
      return [
        { choice: 'use_lock_file', label: 'Use the lock file', explanation: 'Add the packages it lists' },
        ignoreLockFile,
      ];
    case 'unknown_lock_file':
      return [...[...reader, 'lists_no_packages' as const].map(contentsChoice), ignoreLockFile];
    case 'failed_lock_file': {
      const isUnread = kind.error.startsWith("Can't read lines:");
      const wasRead = isUnread || kind.error.startsWith('Packages missing from the file:');
      const last = wasRead ? (['no_other_packages'] as const) : (['lists_no_packages'] as const);
      return [...reader, ...(isUnread ? (['unread_lines_are_no_packages'] as const) : []), ...last].map(contentsChoice);
    }
    case 'lock_file_too_large':
      return (['upload_sbom', 'lists_no_packages'] as const).map(contentsChoice);
    case 'program_without_package_list':
      return [
        ...(question.has_lock_file ? (['use_lock_file'] as const) : []),
        ...(isImage ? (['package_of'] as const) : []),
        ...(['upload_sbom', 'packages', 'no_other_packages'] as const),
      ].map(contentsChoice);
    case 'source_unavailable':
    case 'remaining_source_folder_files':
      return (['upload_sbom', 'packages', 'no_other_packages'] as const).map(contentsChoice);
    case 'checksum_unavailable':
      return [];
  }
}

export function getOpenQuestionChoices(question: OpenQuestion, listedCount = Infinity): QuestionChoice[] {
  const marked = question.suggestions.map((suggestion) => choiceOfSuggestion(question, suggestion));
  const suggested = question.suggestions.flatMap((suggestion, index): QuestionChoice[] =>
    marked[index] || question.kind.type === 'static_libraries_linked' ? [] : [{ choice: `suggestion:${index}`, label: suggestionLabel(question, suggestion, listedCount), explanation: suggestionExplanation(question, suggestion) }],
  );
  const typed = typedChoices(question).map((option) =>
    marked.includes(option.choice) ? { ...option, explanation: formatFoundInText(question.suggestions[marked.indexOf(option.choice)], question.suggestions) } : option,
  );
  return [...suggested, ...typed];
}

export const plainStatementChoices: readonly string[] = ['use_lock_file', 'no_other_packages', 'lists_no_packages', 'no_version'];

const choicesForSeveral: ChoiceId[] = ['license', 'own_license', 'creator', 'version', 'no_version', 'use_lock_file', 'packages', 'no_other_packages', 'lists_no_packages', 'libraries', 'no_libraries'];

const questionNouns: Partial<Record<OpenQuestion['kind']['type'], [singular: string, plural: string]>> = {
  unknown_lock_file: ['lock file', 'lock files'],
  lock_file_too_large: ['lock file', 'lock files'],
  failed_lock_file: ['lock file not fully read', 'lock files not fully read'],
  subfolder_lock_file_lists_program: ['lock file in a subfolder', 'lock files in subfolders'],
  program_without_package_list: ['program', 'programs'],
  remaining_source_folder_files: ['package with other contents', 'packages with other contents'],
};

export function formatNoCommonAnswerText(questions: readonly OpenQuestion[]): string {
  const counts = new Map<string, { count: number; pluralNoun: string }>();
  for (const { kind } of questions) {
    const [noun, pluralNoun] = questionNouns[kind.type] ?? ['question', 'questions'];
    counts.set(noun, { count: (counts.get(noun)?.count ?? 0) + 1, pluralNoun });
  }
  const parts = [...counts].map(([noun, { count, pluralNoun }]) => plural(count, noun, pluralNoun));
  return `${listNames(parts, Infinity)} have no common answer.`;
}

export function sharedOpenQuestionChoices(questions: readonly OpenQuestion[]): QuestionChoice[] {
  const [first, ...others] = questions.map((question) => getOpenQuestionChoices({ ...question, suggestions: [] }));
  return (first ?? []).filter(
    ({ choice }) => choicesForSeveral.includes(choice) && others.every((choices) => choices.some((other) => other.choice === choice)),
  );
}
