/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { OpenQuestion } from '@core/models';
import { type OpenQuestionGroupKind, getQuestionKey, groupOpenQuestionsByKind, isLockFileReadingRestarted, moveLicenseNameToField, questionHeading, questionRowSecondLine, removeCollapsedKind } from './open-sbom-questions-by-kind';
import { applySbomSaveReply } from './merge-save-reply';
import { buildOpenQuestion, buildPackageRow, buildSaveAnswersReply, buildSbomPage } from './sbom-page.testing';

const nameOf = (id: string) => (id === 'product' ? 'gateway' : id.split('@')[0]);
const heading = (fields: Partial<OpenQuestion>) => questionHeading(buildOpenQuestion(fields), nameOf);

describe('groupOpenQuestionsByKind', () => {
  it('groups questions: manufacturer, product license, missing license, missing creator, unknown contents, source not available, checksum missing, added packages to check, missing version, libraries inside programs, software not delivered', () => {
    const questions = [
      buildOpenQuestion({ package: 'product', kind: { type: 'required_software_not_delivered' }, field: 'added_packages', question: 'not-delivered' }),
      buildOpenQuestion({ kind: { type: 'static_libraries_linked', libraries: ['zlib'], unreadable_libraries: [] }, field: 'contents', question: 'libraries' }),
      buildOpenQuestion({ kind: { type: 'missing_version' }, field: 'version' }),
      buildOpenQuestion({ kind: { type: 'added_packages_need_review' }, field: 'added_packages', question: 'inside' }),
      buildOpenQuestion({ kind: { type: 'checksum_unavailable' }, field: 'contents', question: 'checksum' }),
      buildOpenQuestion({ kind: { type: 'source_unavailable' }, field: 'contents', question: 'source' }),
      buildOpenQuestion({ kind: { type: 'program_without_package_list' }, field: 'contents', file: 'bin/tool' }),
      buildOpenQuestion({ kind: { type: 'unknown_lock_file' }, field: 'contents', file: 'custom.lock' }),
      buildOpenQuestion({ kind: { type: 'missing_creator' }, field: 'creator' }),
      buildOpenQuestion({ kind: { type: 'missing_license' }, field: 'declared_license' }),
      buildOpenQuestion({ kind: { type: 'missing_license' }, field: 'license' }),
      buildOpenQuestion({ package: 'product', kind: { type: 'missing_license' }, field: 'license' }),
      buildOpenQuestion({ package: 'product', kind: { type: 'manufacturer' }, field: 'creator' }),
    ];
    const groups = groupOpenQuestionsByKind(questions);
    expect(groups.map(({ heading, questions }) => [heading, questions.length])).toEqual([
      ['Manufacturer', 1],
      ['Product license', 1],
      ['Missing license', 2],
      ['Missing creator', 1],
      ['Unknown contents', 2],
      ['Source not available', 1],
      ['Checksum missing', 1],
      ['Added packages to check', 1],
      ['Missing version', 1],
      ['Libraries inside programs', 1],
      ['Software not delivered', 1],
    ]);
  });

  it('puts every contents question about files into one group and corrected values into their own', () => {
    const contents: OpenQuestion['kind'][] = [
      { type: 'failed_lock_file', error: 'line 3' },
      { type: 'lock_file_too_large' },
      { type: 'subfolder_lock_file_lists_program' },
      { type: 'remaining_source_folder_files', lock_files: 2, programs: 1, lock_file_paths: [], program_paths: [] },
    ];
    const groups = groupOpenQuestionsByKind([
      ...contents.map((kind) => buildOpenQuestion({ kind, field: 'contents' })),
      buildOpenQuestion({ kind: { type: 'corrected_source_differs' }, field: 'purl' }),
    ]);
    expect(groups.map(({ heading, questions }) => [heading, questions.length])).toEqual([['Unknown contents', 4], ['Corrected values to check', 1]]);
  });
});

describe('removeCollapsedKind', () => {
  it('returns the same set when the group is already open', () => {
    const kinds = new Set<OpenQuestionGroupKind>(['missing_license', 'missing_creator']);
    expect([...removeCollapsedKind(kinds, 'missing_license')]).toEqual(['missing_creator']);
    expect(removeCollapsedKind(kinds, 'unknown_contents')).toBe(kinds);
    expect(removeCollapsedKind(kinds, undefined)).toBe(kinds);
  });
});

describe('getQuestionKey', () => {
  it('tells two files of one package apart and stays the same when reading the file failed', () => {
    const unknown = buildOpenQuestion({ field: 'contents', question: 'lock-file:a.lock' });
    const failed = { ...unknown, kind: { type: 'failed_lock_file' as const, error: 'line 3' } };
    expect(getQuestionKey(failed)).toBe(getQuestionKey(unknown));
    expect(getQuestionKey({ ...unknown, question: 'lock-file:b.lock' })).not.toBe(getQuestionKey(unknown));
    expect(getQuestionKey({ ...unknown, question: undefined })).toBe(getQuestionKey({ ...unknown, question: null }));
  });
});

describe('questionRowSecondLine', () => {
  const secondLine = (file: string, fields: Partial<OpenQuestion> = {}) =>
    questionRowSecondLine(buildOpenQuestion({ kind: { type: 'unknown_lock_file' }, field: 'contents', file, ...fields }));

  it('shows the folders of a file, so that two files with the same name differ', () => {
    expect(secondLine('src/deps.lock')).toBe('deps.lock');
    expect(secondLine('src/docs/website/package-lock.json')).toBe('docs/website/package-lock.json');
    expect(secondLine('src/a/b/c/package-lock.json')).toBe('…/b/c/package-lock.json');
    expect(secondLine('src!/linux-7.3/deps.lock')).toBe('linux-7.3/deps.lock');
    expect(secondLine('out/bin/rg!/.dep-v0')).toBe('bin/rg');
  });

  it('adds what is known about the file', () => {
    expect(secondLine('src/deps.lock', { other_package_ids: ['b@1'] })).toBe('deps.lock, in 2 packages');
    expect(secondLine('src/web/yarn.lock', { kind: { type: 'failed_lock_file', error: 'line 3' } })).toBe('web/yarn.lock, not fully read');
  });

  it('shows the path of the only file that remains in a source folder', () => {
    const remaining = (lockFiles: string[], programs: string[]) =>
      secondLine('', { file: null, kind: { type: 'remaining_source_folder_files', lock_files: lockFiles.length, programs: programs.length, lock_file_paths: lockFiles, program_paths: programs } });
    expect(remaining(['src/a/b/c/deps.lock'], [])).toBe('…/b/c/deps.lock');
    expect(remaining([], ['src/bin/tool'])).toBe('bin/tool');
    expect(remaining(['src/a.lock'], ['src/bin/tool'])).toBe('');
  });

  it('shows no value that only the server understands', () => {
    const suggestions = (value: string) => ({ suggestions: [{ value, found_in: 'earlier answer', invalid_spdx_expression: false }] });
    expect(questionRowSecondLine(buildOpenQuestion({ kind: { type: 'source_unavailable' }, field: 'contents', question: 'source', ...suggestions('no_other_packages') }))).toBe('');
    const libraries = buildOpenQuestion({ kind: { type: 'static_libraries_linked', libraries: ['zlib'], unreadable_libraries: [] }, field: 'contents' });
    expect(questionRowSecondLine(libraries)).toBe('Static libraries that the build had available');
    expect(questionRowSecondLine(buildOpenQuestion({ kind: { type: 'missing_version' }, field: 'version', ...suggestions('null') }))).toBe('');
    expect(questionRowSecondLine(buildOpenQuestion({ kind: { type: 'missing_version' }, field: 'version', ...suggestions('1.2') }))).toBe('Suggestion: 1.2');
    const different = ['MIT', 'ISC'].map((value) => ({ value, found_in: `${value}.txt`, invalid_spdx_expression: false }));
    expect(questionRowSecondLine(buildOpenQuestion({ suggestions: different, suggestions_differ: true }))).toBe('Different suggestions');
  });
});

describe('moveLicenseNameToField', () => {
  const name = { value: 'Acme firmware license', found_in: 'nixpkgs', invalid_spdx_expression: true };
  const detected = { value: 'MIT', found_in: 'src/LICENSE', confidence: 0.98, invalid_spdx_expression: false };
  const earlier = { value: 'ISC', found_in: 'earlier answer', invalid_spdx_expression: false };

  it('offers a license name without a license ID as information, not as an answer', () => {
    const moved = moveLicenseNameToField(buildOpenQuestion({ suggestions: [detected, name] }));
    expect(moved.suggestions).toEqual([detected]);
    expect(moved.non_spdx_license_names).toEqual([name]);
    expect(questionRowSecondLine(moveLicenseNameToField(buildOpenQuestion({ suggestions: [name] })))).toBe('Acme firmware license');
  });

  it('keeps all license names without a license ID', () => {
    const second = { value: 'Vendor terms', found_in: 'README', invalid_spdx_expression: true };
    const moved = moveLicenseNameToField(buildOpenQuestion({ suggestions: [name, detected, second] }));
    expect(moved.suggestions).toEqual([detected]);
    expect(moved.non_spdx_license_names).toEqual([name, second]);
  });

  it('keeps licenses that can be saved', () => {
    for (const suggestions of [[detected], [earlier, { value: 'MIT', found_in: 'nixpkgs', invalid_spdx_expression: false }]]) {
      const question = buildOpenQuestion({ suggestions });
      expect(moveLicenseNameToField(question)).toBe(question);
    }
    const creator = buildOpenQuestion({ kind: { type: 'missing_creator' }, field: 'creator', suggestions: [{ ...name, invalid_spdx_expression: false }] });
    expect(moveLicenseNameToField(creator)).toBe(creator);
    const product = buildOpenQuestion({ package: 'product', suggestions: [{ value: 'MIT', found_in: 'gateway@2.4.0', invalid_spdx_expression: false }] });
    expect(moveLicenseNameToField(product)).toBe(product);
  });
});

describe('questionHeading', () => {
  it('leaves out the name of the product, because the page title has it', () => {
    expect(heading({ package: 'product', kind: { type: 'manufacturer' }, field: 'creator' })).toBe('Manufacturer');
    expect(heading({ package: 'product', kind: { type: 'missing_license' }, field: 'license' })).toBe('Product license');
    expect(heading({ package: 'product', kind: { type: 'required_software_not_delivered' }, field: 'added_packages' })).toBe('Required software not delivered');
  });

  it('asks about packages and files by their name', () => {
    expect(heading({ package: 'ring@0.17.8' })).toBe('License of ring');
    expect(heading({ package: 'ring@0.17.8', kind: { type: 'missing_creator' }, field: 'creator' })).toBe('Creator of ring');
    expect(heading({ kind: { type: 'unknown_lock_file' }, field: 'contents', file: 'deps/custom.lock' })).toBe('Contents of custom.lock');
    expect(heading({ package: 'blob@1', kind: { type: 'source_unavailable' }, field: 'contents' })).toBe('Contents of blob');
    expect(heading({ package: 'ui@1', kind: { type: 'subfolder_lock_file_lists_program' }, field: 'contents', file: 'src/docs/website/package-lock.json' }))
      .toBe('Packages of ui in docs/website/package-lock.json');
  });
});

describe('isLockFileReadingRestarted', () => {
  it('is true for questions about unread files while the server reads packages', () => {
    const [unknown, failed, license] = [buildOpenQuestion({ kind: { type: 'unknown_lock_file' } }), buildOpenQuestion({ kind: { type: 'failed_lock_file', error: 'line 3' } }), buildOpenQuestion()];
    const answersFor = (packages_being_read: boolean) => [unknown, failed, license].map((question) => isLockFileReadingRestarted(buildSbomPage({ packages_being_read }), question));
    expect(answersFor(true)).toEqual([true, true, false]);
    expect(answersFor(false)).toEqual([false, false, false]);
  });
});

describe('applySbomSaveReply', () => {
  it('replaces changed packages, adds new ones, drops removed ones and takes everything else from the reply', () => {
    const page = buildSbomPage({ packages: [buildPackageRow('a@1'), buildPackageRow('b@1'), buildPackageRow('c@1')], questions: [buildOpenQuestion()] });
    const { sbom } = buildSaveAnswersReply({ packages: [buildPackageRow('b@1', { license: 'MIT' }), buildPackageRow('d@1')], removed_packages: ['c@1'] });
    const merged = applySbomSaveReply(page, sbom);
    expect(merged.packages.map(({ id, license }) => [id, license])).toEqual([['a@1', null], ['b@1', 'MIT'], ['d@1', null]]);
    expect(merged.questions).toEqual([]);
    expect(merged.change_key).toBe('k2');
    expect(merged).not.toHaveProperty('removed_packages');
    expect(page.packages).toHaveLength(3);
  });

  it('sorts new packages like a full load', () => {
    const page = buildSbomPage({ packages: [buildPackageRow('a@1'), buildPackageRow('b@1')] });
    const { sbom } = buildSaveAnswersReply({ packages: [buildPackageRow('Z@1'), buildPackageRow('b-core@1')] });
    expect(applySbomSaveReply(page, sbom).packages.map(({ id }) => id)).toEqual(['Z@1', 'a@1', 'b-core@1', 'b@1']);
  });

  it('a complete reply replaces the whole package list', () => {
    const page = buildSbomPage({ packages: [buildPackageRow('a@1'), buildPackageRow('b@1')] });
    const { sbom } = buildSaveAnswersReply({ packages: [buildPackageRow('b@2')], all_packages_returned: true });
    expect(applySbomSaveReply(page, sbom).packages.map(({ id }) => id)).toEqual(['b@2']);
  });

  it('a reply without packages, because a new build is being read, keeps the shown packages', () => {
    const page = buildSbomPage({ packages: [buildPackageRow('a@1')] });
    const { sbom } = buildSaveAnswersReply({ state: { type: 'reading', done: 0, total: 1 }, all_packages_returned: true });
    expect(applySbomSaveReply(page, sbom)).toEqual({ ...page, change_key: 'k2', state: { type: 'reading', done: 0, total: 1 } });
  });
});
