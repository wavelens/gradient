/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { OpenQuestion } from '@core/models';
import { buildOpenQuestion } from '../release-sbom-page/sbom-page.testing';
import { formatFoundInText, formatNoCommonAnswerText, getInitialCheckedLibraries, getOpenQuestionChoices, sharedOpenQuestionChoices } from './question-choices';

const contents = (kind: OpenQuestion['kind'], fields: Partial<OpenQuestion> = {}) =>
  buildOpenQuestion({ package: 'gateway@2.4.0', kind, field: 'contents', question: 'q', file: 'bin/gateway', ...fields });

const choicesOf = (question: OpenQuestion) => getOpenQuestionChoices(question).map(({ choice }) => choice);

describe('getOpenQuestionChoices', () => {
  it('shows suggestions first and where they come from', () => {
    const question = buildOpenQuestion({ suggestions: [{ value: 'ISC AND OpenSSL', found_in: 'LICENSE', confidence: 0.98, invalid_spdx_expression: false }, { value: 'MIT', found_in: 'nixpkgs', invalid_spdx_expression: false }] });
    expect(getOpenQuestionChoices(question)).toEqual([
      { choice: 'suggestion:0', label: 'ISC AND OpenSSL', explanation: 'Found in LICENSE, 98 % match' },
      { choice: 'suggestion:1', label: 'MIT', explanation: 'From nixpkgs' },
      { choice: 'license', label: 'Another known license', explanation: '' },
      { choice: 'own_license', label: 'Your own license', explanation: 'Give it a name and paste the text' },
    ]);
  });

  it('says that the text of a GNU license is the same for "only" and "or later"', () => {
    const found = (value: string, confidence?: number) => formatFoundInText({ value, found_in: 'COPYING', confidence, invalid_spdx_expression: false });
    for (const license of ['GPL-3.0-only', 'LGPL-2.1-only', 'AGPL-3.0-only']) {
      expect(found(license, 0.98)).toBe('Found in COPYING, 98 % match, same text for "only" and "or later"');
      expect(found(license)).toBe('Found in COPYING');
    }
    expect(found('GFDL-1.3-only', 0.98)).toBe('Found in COPYING, 98 % match');
    expect(found('GPL-3.0-only AND MIT', 0.98)).toBe('Found in COPYING, 98 % match');
  });

  it('a source no cache has: upload an SBOM, type the packages, or it contains no other packages', () => {
    expect(choicesOf(contents({ type: 'source_unavailable' }))).toEqual(['upload_sbom', 'packages', 'no_other_packages']);
  });

  it('a too large lock file offers only Upload an SBOM and It lists no packages', () => {
    expect(choicesOf(contents({ type: 'lock_file_too_large' }))).toEqual(['upload_sbom', 'lists_no_packages']);
  });

  it('unread lines and a reader error offer the readers, It lists no packages and These lines are no packages', () => {
    const same = ['choose_columns', 'upload_reader', 'upload_sbom'];
    expect(choicesOf(contents({ type: 'unknown_lock_file' }))).toEqual([...same, 'lists_no_packages', 'no_other_packages']);
    expect(choicesOf(contents({ type: 'failed_lock_file', error: 'Unexpected end of file' }))).toEqual([...same, 'lists_no_packages']);
    expect(choicesOf(contents({ type: 'failed_lock_file', error: "Can't read lines: 3, 7" }))).toEqual([...same, 'unread_lines_are_no_packages', 'no_other_packages']);
  });

  it('binary: offers the lock file next to it, supplier SBOM, typed list, none', () => {
    const kind = { type: 'program_without_package_list' } as const;
    expect(choicesOf(contents(kind, { has_lock_file: true }))).toEqual(['use_lock_file', 'upload_sbom', 'packages', 'no_other_packages']);
    expect(choicesOf(contents(kind))).toEqual(['upload_sbom', 'packages', 'no_other_packages']);
  });

  it('an image also offers another package of the evaluation', () => {
    const kind = { type: 'program_without_package_list' } as const;
    expect(choicesOf(contents(kind, { file: 'firmware/rootfs.squashfs.zst' }))).toEqual(['package_of', 'upload_sbom', 'packages', 'no_other_packages']);
  });

  it('added packages to check: Still the same saves the list for the new version', () => {
    const question = buildOpenQuestion({
      kind: { type: 'added_packages_need_review' }, field: 'added_packages', question: 'inside',
      suggestions: [{ value: '[{"name":"zlib","version":"1.3"},{"name":"openssl","version":""}]', found_in: 'earlier answer', invalid_spdx_expression: false }],
    });
    expect(getOpenQuestionChoices(question)).toEqual([
      { choice: 'suggestion:0', label: 'Still the same', explanation: 'zlib 1.3 and openssl' },
      { choice: 'packages', label: 'Change the list', explanation: '' },
    ]);
  });

  it('Checksum missing has only Read again', () => {
    expect(choicesOf(contents({ type: 'checksum_unavailable' }))).toEqual([]);
  });

  it('marks an earlier answer at its own choice instead of listing it twice', () => {
    const question = contents({ type: 'program_without_package_list' }, { suggestions: [{ value: 'no_other_packages', found_in: 'earlier answer', invalid_spdx_expression: false }] });
    expect(getOpenQuestionChoices(question).at(-1)).toEqual({ choice: 'no_other_packages', label: 'No other packages', explanation: 'Your earlier answer' });
    expect(choicesOf(question)).not.toContain('suggestion:0');
  });
});

describe('formatNoCommonAnswerText', () => {
  const lockFile = contents({ type: 'unknown_lock_file' });
  const tooLarge = contents({ type: 'lock_file_too_large' });
  const program = contents({ type: 'program_without_package_list' });
  const partlyRead = contents({ type: 'failed_lock_file', error: "Can't read lines: 3" });
  const unreadable = contents({ type: 'failed_lock_file', error: 'Unexpected end of file' });
  const inSubfolder = contents({ type: 'subfolder_lock_file_lists_program' });
  const remaining = contents({ type: 'remaining_source_folder_files', lock_files: 2, programs: 1, lock_file_paths: [], program_paths: [] });

  it('counts each kind of the selected questions', () => {
    expect(formatNoCommonAnswerText([lockFile, program, tooLarge, lockFile, program])).toBe('3 lock files and 2 programs have no common answer.');
    expect(formatNoCommonAnswerText([program, partlyRead, lockFile, inSubfolder, remaining])).toBe(
      '1 program, 1 lock file not fully read, 1 lock file, 1 lock file in a subfolder and 1 package with other contents have no common answer.',
    );
  });

  it('names a single kind when its questions differ in their answers', () => {
    expect(sharedOpenQuestionChoices([partlyRead, unreadable])).toEqual([]);
    expect(formatNoCommonAnswerText([partlyRead, unreadable])).toBe('2 lock files not fully read have no common answer.');
  });
});

describe('sharedOpenQuestionChoices', () => {
  it('leaves only answers that fit every selected question', () => {
    const program = contents({ type: 'program_without_package_list' }, { has_lock_file: true });
    const source = contents({ type: 'source_unavailable' });
    expect(sharedOpenQuestionChoices([program, source]).map(({ choice }) => choice)).toEqual(['packages', 'no_other_packages']);
    const lockFiles = [contents({ type: 'unknown_lock_file' }), contents({ type: 'lock_file_too_large' })];
    expect(sharedOpenQuestionChoices(lockFiles).map(({ choice }) => choice)).toEqual(['lists_no_packages']);
    const programs = [['zlib'], ['openssl', 'zlib']].map((libraries) => contents({ type: 'static_libraries_linked', libraries, unreadable_libraries: [] }));
    expect(sharedOpenQuestionChoices(programs).map(({ choice }) => choice)).toEqual(['libraries', 'no_libraries']);
    expect(getInitialCheckedLibraries(programs)).toEqual([]);
    const ring = buildOpenQuestion({ suggestions: [{ value: 'ISC', found_in: 'LICENSE', invalid_spdx_expression: false }] });
    expect(sharedOpenQuestionChoices([ring, buildOpenQuestion()]).map(({ choice }) => choice)).toEqual(['license', 'own_license']);
  });
});

describe('getInitialCheckedLibraries', () => {
  const program = (libraries: string[], suggested: string[], unreadable: string[] = []) => contents(
    { type: 'static_libraries_linked', libraries, unreadable_libraries: unreadable },
    { suggestions: [{ value: JSON.stringify({ libraries: suggested }), found_in: 'the build environment of the static program', invalid_spdx_expression: false }] },
  );

  it('contains only libraries that are suggested for every program with this library', () => {
    expect(getInitialCheckedLibraries([program(['zlib', 'gcc'], ['zlib', 'gcc'])])).toEqual(['gcc', 'zlib']);
    expect(getInitialCheckedLibraries([program(['zlib', 'gcc'], ['zlib', 'gcc']), program(['zlib', 'musl'], ['musl'])])).toEqual(['gcc', 'musl']);
    expect(getInitialCheckedLibraries([program(['zlib', 'gcc'], ['zlib', 'gcc'], ['zlib'])])).toEqual(['gcc']);
  });
});

describe('formatFoundInText', () => {
  it('names the places the server knows', () => {
    const text = (found_in: string) => formatFoundInText({ value: 'MIT', found_in, invalid_spdx_expression: false });
    expect(text('earlier answer')).toBe('Your earlier answer');
    expect(text('nixpkgs')).toBe('From nixpkgs');
    expect(text('license file of a subfolder: vendor/x/LICENSE')).toBe('Found in a subfolder: vendor/x/LICENSE');
    expect(text('Cargo.lock')).toBe('Found in Cargo.lock');
    expect(text('src!/linux-7.3/COPYING')).toBe('Found in linux-7.3/COPYING');
    expect(text('license file of a subfolder: srcs.0!/vendor/x/LICENSE')).toBe('Found in a subfolder: vendor/x/LICENSE');
  });

  it('names the source folder when two suggestions are from files that look the same', () => {
    const suggestions = [0, 1].map((folder) => ({ value: folder ? 'MIT' : 'ISC', found_in: `srcs.${folder}!/LICENSE`, invalid_spdx_expression: false }));
    expect(getOpenQuestionChoices(buildOpenQuestion({ suggestions })).map(({ explanation }) => explanation).slice(0, 2)).toEqual(['Found in srcs.0/LICENSE', 'Found in srcs.1/LICENSE']);
  });
});
