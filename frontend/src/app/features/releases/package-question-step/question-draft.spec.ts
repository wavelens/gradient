/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { OpenQuestion } from '@core/models';
import type { OpenQuestionWithNonSpdxNamesAndSameShortPaths } from '../release-sbom-page/open-sbom-questions-by-kind';
import { buildOpenQuestion } from '../release-sbom-page/sbom-page.testing';
import { getOpenQuestionChoices } from './question-choices';
import { QuestionDraft, canAcceptFirstAnswer, createInitialValuesFromFirstSuggestion, defaultAnswerWithSource, getSaveError, questionsForAcceptRequest, saveAnswersFromQuestion } from './question-draft';

function answersOf(question: OpenQuestion, changes: Partial<QuestionDraft> = {}, sameAnswerFor?: OpenQuestion[]) {
  return saveAnswersFromQuestion(question, { ...createInitialValuesFromFirstSuggestion(question), ...changes }, sameAnswerFor);
}

const errorOf = (question: OpenQuestion, changes: Partial<QuestionDraft> = {}) =>
  getSaveError(question, { ...createInitialValuesFromFirstSuggestion(question), ...changes });

const ring = buildOpenQuestion({
  suggestions: [{ value: 'ISC AND OpenSSL', found_in: 'LICENSE', confidence: 0.98, invalid_spdx_expression: false }],
  same_license_file: ['ring-core@0.17.8'],
});
const lockFile = buildOpenQuestion({ package: 'gateway@2.4.0', kind: { type: 'unknown_lock_file' }, field: 'contents', question: 'lock-file:a.lock', file: 'a.lock' });

const linked = (libraries: string[], unreadable: string[] = []) => buildOpenQuestion({
  kind: { type: 'static_libraries_linked', libraries: ['openssl', 'zlib'], unreadable_libraries: unreadable }, field: 'contents', question: 'static-libraries',
  suggestions: [{ value: JSON.stringify({ libraries }), found_in: 'earlier answer', invalid_spdx_expression: false }],
});

describe('saveAnswersFromQuestion', () => {
  it('checks Also for ring-core by default and saves both', () => {
    expect(answersOf(ring)).toEqual([
      { package: 'ring@0.17.8', field: 'license', question: null, value: 'ISC AND OpenSSL' },
      { package: 'ring-core@0.17.8', field: 'license', question: null, value: 'ISC AND OpenSSL' },
    ]);
    expect(answersOf(ring, { manualPackageTicks: { 'ring-core@0.17.8': false } })).toHaveLength(1);
  });

  it('leaves out packages with another looked-up license than the saved one', () => {
    const gateway: OpenQuestionWithNonSpdxNamesAndSameShortPaths = {
      ...buildOpenQuestion({
        package: 'gateway@1', suggestions: [{ value: 'MIT', found_in: 'deps.acme.example', invalid_spdx_expression: false }], same_license_file: ['ring@1', 'zlib@1', 'hyper@1'],
      }),
      other_package_licenses_by_id: { 'ring@1': 'Apache-2.0', 'zlib@1': 'MIT' },
    };
    const savedFor = (changes: Partial<QuestionDraft>) => answersOf(gateway, changes).map(({ package: id }) => id);
    expect(savedFor({})).toEqual(['gateway@1', 'zlib@1', 'hyper@1']);
    expect(savedFor({ choice: 'license', license: 'Apache-2.0' })).toEqual(['gateway@1', 'ring@1', 'hyper@1']);
    expect(savedFor({ choice: 'license', license: 'LicenseRef-acme-eula' })).toEqual(['gateway@1', 'hyper@1']);
    expect(savedFor({ manualPackageTicks: { 'ring@1': true, 'hyper@1': false } })).toEqual(['gateway@1', 'ring@1', 'zlib@1']);
  });

  it('answers once for packages that share the question', () => {
    expect(answersOf({ ...lockFile, other_package_ids: ['tool@1'] }, { choice: 'lists_no_packages', reason: 'Only settings' })).toEqual([
      { package: 'gateway@2.4.0', field: 'contents', question: 'lock-file:a.lock', value: 'lists_no_packages', reason: 'Only settings' },
    ]);
  });

  it('Same answer for 12 selected saves one request', () => {
    const ids = Array.from({ length: 12 }, (_, index) => `p${index}@1`);
    const answers = answersOf(buildOpenQuestion({ package: 'p0@1' }), { choice: 'license', license: 'MIT' }, ids.map((id) => buildOpenQuestion({ package: id })));
    expect(answers.map(({ package: id }) => id)).toEqual(ids);
  });

  it('sends the earlier answer in its own form', () => {
    const earlier = (fields: Partial<OpenQuestion>, value: string) => answersOf(buildOpenQuestion({ ...fields, suggestions: [{ value, found_in: 'earlier answer', invalid_spdx_expression: false }] }))[0]?.value;
    expect(earlier({ kind: { type: 'missing_creator' }, field: 'creator' }, '{"name":"Brian","email_or_url":"b@example.org"}')).toEqual({ name: 'Brian', email_or_url: 'b@example.org' });
    expect(earlier({ kind: { type: 'missing_version' }, field: 'version' }, 'null')).toBeNull();
    expect(earlier({ kind: { type: 'program_without_package_list' }, field: 'contents' }, 'no_other_packages')).toBe('no_other_packages');
    expect(earlier({ kind: { type: 'added_packages_need_review' }, field: 'added_packages', question: 'inside' }, '[{"name":"zlib","version":"1.3"}]')).toEqual([{ name: 'zlib', version: '1.3' }]);
  });

  it('asks for the file again after an uploaded SBOM', () => {
    const question = { ...lockFile, suggestions: [{ value: 'uploaded_sbom', found_in: 'earlier answer', invalid_spdx_expression: false }] };
    expect(createInitialValuesFromFirstSuggestion(question).choice).toBe('upload_sbom');
    expect(errorOf(question)).toBe('Choose a file');
  });

  it('libraries: none is ticked without a suggestion, only a tick or None of these can be saved', () => {
    const question = buildOpenQuestion({ kind: { type: 'static_libraries_linked', libraries: ['zlib', 'openssl'], unreadable_libraries: [] }, field: 'contents', question: 'libraries' });
    expect(createInitialValuesFromFirstSuggestion(question)).toMatchObject({ choice: 'libraries', checkedLibraryNames: [] });
    expect(errorOf(question)).toBe('Choose a library or None of these');
    expect(errorOf(question, { checkedLibraryNames: ['openssl'] })).toBeNull();
    expect(errorOf(question, { choice: 'no_libraries' })).toBeNull();
    expect(answersOf(question, { choice: 'no_libraries', checkedLibraryNames: ['openssl'] })[0].value).toEqual({ libraries: [] });
    expect(answersOf(question, { checkedLibraryNames: ['openssl'] })[0].value).toEqual({ libraries: ['openssl'] });
  });

  it('libraries: the libraries of an earlier answer are ticked if they are still in the list', () => {
    for (const [earlier, ticked] of [[['zlib', 'zlib-old'], ['zlib']], [['zlib-old'], []], [[], []], [['openssl', 'zlib'], ['openssl', 'zlib']]]) {
      const question = linked(earlier);
      expect(getOpenQuestionChoices(question).map(({ choice }) => choice)).toEqual(['libraries', 'no_libraries']);
      expect(createInitialValuesFromFirstSuggestion(question).choice).toBe(earlier.length ? 'libraries' : 'no_libraries');
      expect(answersOf(question)[0].value).toEqual({ libraries: ticked });
      expect(canAcceptFirstAnswer(question)).toBe(ticked.length === 2);
    }
  });

  it('libraries: a library that could not be read is never ticked at the start', () => {
    const question = linked(['openssl', 'zlib'], ['zlib']);
    expect(answersOf(question)[0].value).toEqual({ libraries: ['openssl'] });
    expect(canAcceptFirstAnswer(question)).toBe(false);
  });

  it('libraries of several programs: each program gets only ticked libraries of its own list', () => {
    const programs = [['openssl', 'zlib'], ['zlib', 'zstd'], ['openssl']].map((libraries, index) =>
      buildOpenQuestion({ package: `p${index}@1`, kind: { type: 'static_libraries_linked', libraries, unreadable_libraries: [] }, field: 'contents', question: 'static-libraries' }));
    const saved = (checkedLibraryNames: string[]) => answersOf(programs[0], { checkedLibraryNames }, programs).map(({ package: id, value }) => [id, value]);
    expect(saved(['openssl', 'zlib', 'zstd'])).toEqual([['p0@1', { libraries: ['openssl', 'zlib'] }], ['p1@1', { libraries: ['zlib', 'zstd'] }], ['p2@1', { libraries: ['openssl'] }]]);
    expect(saved(['zlib', 'zstd'])).toEqual([['p0@1', { libraries: ['zlib'] }], ['p1@1', { libraries: ['zlib', 'zstd'] }], ['p2@1', { libraries: [] }]]);
  });

  it('No required software saves an empty list, Add required software adds rows', () => {
    const question = buildOpenQuestion({ package: 'product', kind: { type: 'required_software_not_delivered' }, field: 'added_packages', question: 'not-delivered' });
    expect(errorOf(question)).toBe('Choose an answer');
    expect(answersOf(question, { choice: 'no_packages' })[0].value).toEqual([]);
    const packages = [{ name: ' PostgreSQL ', version: '16' }, { name: '', version: '' }];
    expect(answersOf(question, { choice: 'packages', packages })[0].value).toEqual([{ name: 'PostgreSQL', version: '16' }]);
  });

  it('missing version: a text field or It has no version', () => {
    const question = buildOpenQuestion({ kind: { type: 'missing_version' }, field: 'version' });
    expect(answersOf(question, { choice: 'version', version: ' 1.2 ' })[0].value).toBe('1.2');
    expect(answersOf(question, { choice: 'no_version' })[0].value).toBeNull();
  });

  it('sends creator, typed packages, another package and unread lines as the server reads them', () => {
    const creator = buildOpenQuestion({ kind: { type: 'missing_creator' }, field: 'creator' });
    expect(answersOf(creator, { choice: 'creator', creatorName: 'Brian Smith', contact: 'brian@example.org' })[0].value).toEqual({ name: 'Brian Smith', email_or_url: 'brian@example.org' });
    expect(answersOf(lockFile, { choice: 'packages', packages: [{ name: 'zlib', version: '' }] })[0].value).toEqual({ packages: [{ name: 'zlib', version: '' }] });
    expect(answersOf(lockFile, { choice: 'package_of', otherPackage: 'packages.x86_64-linux.tool' })[0].value).toEqual({ package: 'packages.x86_64-linux.tool' });
    expect(answersOf(lockFile, { choice: 'unread_lines_are_no_packages' })[0].value).toBe('unread_lines_are_no_packages');
  });
});

describe('canAcceptFirstAnswer', () => {
  const contents = (kind: OpenQuestion['kind'], value?: string) =>
    buildOpenQuestion({ kind, field: 'contents', question: 'q', suggestions: value ? [{ value, found_in: 'earlier answer', invalid_spdx_expression: false }] : [] });

  it('is true for a preselected answer without a missing input and names this answer', () => {
    const accepted: [OpenQuestion, string][] = [
      [ring, 'ISC AND OpenSSL'],
      [contents({ type: 'static_libraries_linked', libraries: ['a', 'b', 'c', 'd', 'e'], unreadable_libraries: [] }, JSON.stringify({ libraries: ['a', 'b', 'c', 'd', 'e'] })), 'a, b, c, d, e'],
      [contents({ type: 'subfolder_lock_file_lists_program' }, 'no_other_packages'), 'Ignore the lock file'],
      [contents({ type: 'program_without_package_list' }, JSON.stringify({ packages: ['a', 'b', 'c', 'd', 'e', 'f'].map((name) => ({ name, version: '1' })) })), 'a 1, b 1, c 1, d 1, e 1 and f 1'],
    ];
    for (const [question, text] of accepted) {
      expect(canAcceptFirstAnswer(question)).toBe(true);
      expect(defaultAnswerWithSource(question).answer).toBe(text);
    }
  });

  it('is false without a preselected answer or if the user has to enter something', () => {
    const creator = buildOpenQuestion({ kind: { type: 'missing_creator' }, field: 'creator' });
    const others = [contents({ type: 'static_libraries_linked', libraries: ['a'], unreadable_libraries: [] }), contents({ type: 'subfolder_lock_file_lists_program' }), contents({ type: 'unknown_lock_file' }, 'lists_no_packages'), contents({ type: 'unknown_lock_file' }, 'uploaded_sbom')];
    expect([buildOpenQuestion(), creator, ...others].map(canAcceptFirstAnswer)).toEqual([false, false, false, false, false, false]);
  });
});

describe('suggestions of the server for contents', () => {
  const suggested = (kind: OpenQuestion['kind'], value: string, found_in: string) =>
    buildOpenQuestion({ kind, field: 'contents', question: 'q', suggestions: [{ value, found_in, invalid_spdx_expression: false }] });

  it('programs in a test folder are accepted with the folder as reason', () => {
    const programs = { lock_files: 0, programs: 1, lock_file_paths: [], program_paths: ['tests/build.sh'] };
    const question = suggested({ type: 'remaining_source_folder_files', ...programs }, 'no_other_packages', 'folders for documentation, tests and CI: tests');
    const reason = 'Found in folders for documentation, tests and CI: tests';
    expect(canAcceptFirstAnswer(question)).toBe(true);
    expect(answersOf(question)[0]).toEqual(expect.objectContaining({ value: 'no_other_packages' }));
    expect(defaultAnswerWithSource(question)).toEqual({ answer: 'No other packages', foundIn: reason, packageLines: [] });
  });

  it('the libraries of a static program are accepted with their source', () => {
    const libraries = ['gcc-15.2.0', 'glibc-2.42'];
    const question = suggested({ type: 'static_libraries_linked', libraries, unreadable_libraries: [] }, JSON.stringify({ libraries }), 'the build environment of the static program');
    expect(canAcceptFirstAnswer(question)).toBe(true);
    expect(answersOf(question)[0].value).toEqual({ libraries });
    expect(defaultAnswerWithSource(question).foundIn).toBe('Found in the build environment of the static program');
  });
});

describe('different suggestions', () => {
  const licenses = ['MIT', 'ISC'].map((value) => ({ value, found_in: `${value}.txt`, confidence: 0.98, invalid_spdx_expression: false }));

  it('are all offered, none is preselected or accepted', () => {
    const question = buildOpenQuestion({ suggestions: licenses, suggestions_differ: true });
    expect(getOpenQuestionChoices(question).map(({ label }) => label)).toEqual(expect.arrayContaining(['MIT', 'ISC']));
    expect(createInitialValuesFromFirstSuggestion(question).choice).toBe('');
    expect(canAcceptFirstAnswer(question)).toBe(false);
  });

  it('do not count for Accept, which saves at most 1000 answers', () => {
    const accepted = Array.from({ length: 1001 }, (_, index) => buildOpenQuestion({ package: `a@${index}`, suggestions: [licenses[0]] }));
    const other = buildOpenQuestion({ package: 'b@1', suggestions: licenses, suggestions_differ: true });
    expect(questionsForAcceptRequest([other, accepted[0], buildOpenQuestion()])).toEqual([accepted[0]]);
    expect(questionsForAcceptRequest(accepted)).toHaveLength(1000);
  });
});

describe('canAcceptFirstAnswer for libraries with an earlier answer', () => {
  it.each([
    [[], false],
    [['zlib'], false],
    [['zlib-old'], false],
    [['openssl', 'zlib', 'zlib-old'], false],
    [['zlib', 'openssl'], true],
  ])('earlier libraries %j: %s', (libraries, canAccept) => {
    expect(canAcceptFirstAnswer(linked(libraries))).toBe(canAccept);
  });
});

describe('getSaveError', () => {
  it('asks for what is missing', () => {
    expect(errorOf(ring)).toBeNull();
    expect(errorOf(ring, { choice: 'license', license: '' })).toBe('Enter a license');
    const creator = buildOpenQuestion({ kind: { type: 'missing_creator' }, field: 'creator' });
    expect(errorOf(creator, { choice: 'creator', creatorName: 'Brian', contact: '' })).toBe('Enter a website or an email address');
    expect(errorOf(creator, { choice: 'creator', creatorName: 'Brian', contact: 'brian' })).toBe('Enter a website or an email address');
    expect(errorOf(creator, { choice: 'creator', creatorName: '', contact: 'https://example.org' })).toBe('Enter a name');
    expect(errorOf(lockFile, { choice: 'packages', packages: [{ name: '', version: '1' }] })).toBe('Enter the name of each package');
    expect(errorOf(lockFile, { choice: 'package_of' })).toBe('Choose a package');
  });

  it.each([
    ['1.2.3', 'A source URL starts with https:// or another protocol'],
    ['https://example.org/a b', 'A source URL has no spaces'],
    ['https://example.org/zlib-1.3.tar.gz', null],
    ['git@example.org:zlib/zlib.git', null],
  ])('checks the source URL %s before it is sent', (version, error) => {
    const question = buildOpenQuestion({ kind: { type: 'corrected_source_differs' }, field: 'source_url' });
    expect(errorOf(question, { choice: 'version', version })).toBe(error);
  });

  it('asks for company, name and text of an own license', () => {
    const typed = { choice: 'own_license' as const, licenseName: 'Firmware', licenseText: 'All rights reserved' };
    expect(errorOf(ring, typed)).toBe('Enter the name of your company');
    expect(errorOf(ring, { ...typed, company: 'Acme GmbH', licenseText: '' })).toBe('Paste the text of the license');
    expect(errorOf(ring, { ...typed, company: 'Acme GmbH' })).toBeNull();
  });

  it('It lists no packages asks for a reason', () => {
    expect(errorOf(lockFile, { choice: 'lists_no_packages' })).toBe('Enter a reason');
    expect(errorOf(lockFile, { choice: 'lists_no_packages', reason: 'Only settings' })).toBeNull();
  });

  it('accepts an SBOM only with a file of at most 7 MiB', () => {
    expect(errorOf(lockFile, { choice: 'upload_sbom' })).toBe('Choose a file');
    const file = new File(['{}'], 'a.cdx.json');
    expect(errorOf(lockFile, { choice: 'upload_sbom', file })).toBeNull();
    Object.defineProperty(file, 'size', { value: 7 * 1024 * 1024 + 1 });
    expect(errorOf(lockFile, { choice: 'upload_sbom', file })).toBe('The file is larger than 7 MiB');
  });

  it('accepts a reader of at most 10 MiB', () => {
    const file = new File(['\0asm'], 'reader.wasm');
    Object.defineProperty(file, 'size', { value: 10 * 1024 * 1024, configurable: true });
    expect(errorOf(lockFile, { choice: 'upload_reader', file })).toBeNull();
    Object.defineProperty(file, 'size', { value: 10 * 1024 * 1024 + 1 });
    expect(errorOf(lockFile, { choice: 'upload_reader', file })).toBe('The file is larger than 10 MiB');
  });
});
