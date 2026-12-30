/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { AnswerSummary, HistoryAnswer, OpenQuestionKind, PackageField, ValueOrigin } from '@core/models';
import { getOpenQuestionChoices } from '../../package-question-step/question-choices';
import { saveAnswersFromQuestion } from '../../package-question-step/question-draft';
import { buildOpenQuestion, buildPackageDetails } from '../sbom-page.testing';
import { listEditableValues, valueOriginLabel } from './editable-package-values';
import { buildLicenseChangeQuestion, buildValueChangeQuestion } from './value-change-question';

const nameOf = (id: string) => (id === 'product' ? 'gateway' : id.split('@')[0]);
const answer = (field: PackageField, value: AnswerSummary, question: string | null = null): HistoryAnswer => ({ package: 'ring', field, question, value, reason: null });
const contentsAnswer = (kind: OpenQuestionKind, value: AnswerSummary, typed?: unknown, question: Partial<HistoryAnswer['displayed_question']> = {}): HistoryAnswer => ({
  ...answer('contents', value, 'bin/ring'),
  displayed_question: buildOpenQuestion({ package: 'ring@0.17.8', field: 'contents', question: 'bin/ring', file: 'bin/ring', kind, ...question }),
  full_typed_value: typed,
});
const owner: ValueOrigin = { type: 'answer', user: 'owner', reason: null };

describe('values of a package', () => {
  it('lists each value with its source, also purl, CPE, source URL and answered contents', () => {
    const details = buildPackageDetails('ring@0.17.8', {
      license: { value: 'ISC', source: owner },
      declared_license: 'LicenseRef-ring',
      creator: { name: 'Brian Smith', email_or_url: 'brian@briansmith.org', source: { type: 'manifest', path: 'ring/Cargo.toml' } },
      cpe: 'cpe:2.3:a:ring:ring:0.17.8',
      source_url: 'https://github.com/briansmith/ring',
      answers: [answer('license', { type: 'text', text: 'ISC' }), contentsAnswer({ type: 'program_without_package_list' }, { type: 'no_other_packages' }, 'no_other_packages')],
    });
    expect(listEditableValues(details).map(({ label, value, origin }) => [label, value, origin])).toEqual([
      ['Name', 'ring', 'From the Nix build'],
      ['Version', '0.17.8', 'From the Nix build'],
      ['License', 'ISC', 'Answered by owner'],
      ['Declared license', 'LicenseRef-ring', null],
      ['Creator', 'Brian Smith <brian@briansmith.org>', 'From Cargo.toml'],
      ['Package URL', 'pkg:generic/ring@0.17.8', null],
      ['CPE', 'cpe:2.3:a:ring:ring:0.17.8', null],
      ['Source URL', 'https://github.com/briansmith/ring', null],
      ['ring', 'No other packages', 'Answered'],
    ]);
  });

  it('has no source for software that is not delivered', () => {
    const labels = listEditableValues(buildPackageDetails('postgresql@16', { delivered: false })).map(({ label }) => label);
    expect(labels).toEqual(['Name', 'Version', 'License', 'Declared license', 'Creator', 'Package URL', 'CPE']);
  });

  it('names the file or person a value comes from', () => {
    expect(valueOriginLabel({ type: 'answer', user: 'owner', reason: 'Asked the supplier' })).toBe('Answered by owner: Asked the supplier');
    expect(valueOriginLabel({ type: 'answer', user: null, reason: 'Asked the supplier' })).toBe('Answered: Asked the supplier');
    expect(valueOriginLabel({ type: 'answer', user: null, reason: null })).toBe('Answered');
    expect(valueOriginLabel({ type: 'lock_file', path: 'web/package-lock.json' })).toBe('From package-lock.json');
    expect(valueOriginLabel({ type: 'lock_file', path: 'out/bin/rg!/.dep-v0' })).toBe('From rg');
  });
});

describe('question to change a value', () => {
  const details = buildPackageDetails('ring@0.17.8', { license: { value: 'ISC', source: owner }, creator: { name: 'Brian Smith', email_or_url: 'brian@briansmith.org', source: owner }, source_url: 'https://ring.example' });

  it.each([
    ['license', 'License of ring', 'ISC'],
    ['version', 'Version of ring', '0.17.8'],
    ['name', 'Name of ring', 'ring'],
    ['purl', 'Package URL of ring', 'pkg:generic/ring@0.17.8'],
    ['source_url', 'Source URL of ring', 'https://ring.example'],
  ] as const)('is filled with the present %s', (field, heading, value) => {
    const change = buildValueChangeQuestion(details, field, null, nameOf);
    expect(change.heading).toBe(heading);
    expect(saveAnswersFromQuestion(change.question, change.draft)).toEqual([{ package: 'ring@0.17.8', field, question: null, value }]);
  });

  it('names the source folder when two answered files look the same', () => {
    const answerFor = (file: string) => ({ ...contentsAnswer({ type: 'subfolder_lock_file_lists_program' }, { type: 'no_other_packages' }, 'no_other_packages', { file, question: file }), question: file });
    const answered = buildPackageDetails('ring@0.17.8', { answers: [answerFor('srcs.0!/app/Cargo.lock'), answerFor('srcs.1!/app/Cargo.lock')] });
    expect(buildValueChangeQuestion(answered, 'contents', 'srcs.1!/app/Cargo.lock', nameOf).heading).toBe('Packages of ring in srcs.1/app/Cargo.lock');
  });

  it('keeps name and contact of the creator apart', () => {
    const { question, draft } = buildValueChangeQuestion(details, 'creator', null, nameOf);
    expect(saveAnswersFromQuestion(question, draft)[0].value).toEqual({ name: 'Brian Smith', email_or_url: 'brian@briansmith.org' });
    const withoutName = buildPackageDetails('ring@0.17.8', { creator: { name: null, email_or_url: 'https://ring.example', source: owner } });
    expect(buildValueChangeQuestion(withoutName, 'creator', null, nameOf).draft).toMatchObject({ creatorName: '', contact: 'https://ring.example' });
  });

  const partlyRead: OpenQuestionKind = { type: 'failed_lock_file', error: "Can't read lines: 3" };
  const typedPackages = { packages: [{ name: 'zlib', version: '1.3' }, { name: 'zstd', version: '1.5' }] };

  it.each<[string, HistoryAnswer]>([
    ['no other packages', contentsAnswer({ type: 'program_without_package_list' }, { type: 'no_other_packages' }, 'no_other_packages')],
    ['a lock file with programs', contentsAnswer({ type: 'subfolder_lock_file_lists_program' }, { type: 'use_lock_file' }, 'use_lock_file', { has_lock_file: true })],
    ['some of the libraries', contentsAnswer({ type: 'static_libraries_linked', libraries: ['zlib', 'zstd'], unreadable_libraries: [] }, { type: 'libraries', names: ['zlib'] }, { libraries: ['zlib'] })],
    ['none of the libraries', contentsAnswer({ type: 'static_libraries_linked', libraries: ['zlib', 'zstd'], unreadable_libraries: [] }, { type: 'libraries', names: [] }, { libraries: [] })],
    ['typed packages', contentsAnswer({ type: 'source_unavailable' }, { type: 'packages', package_count: 2 }, typedPackages)],
    ['another package of the release', contentsAnswer({ type: 'program_without_package_list' }, { type: 'package', name: 'packages.x86_64-linux.app' }, { package: 'packages.x86_64-linux.app' }, { file: 'disk.img' })],
    ['lines that are no packages', contentsAnswer(partlyRead, { type: 'unread_lines_are_no_packages' }, 'unread_lines_are_no_packages')],
    ['typed packages for a lock file', contentsAnswer(partlyRead, { type: 'packages', package_count: 2 }, typedPackages)],
  ])('opens with the saved answer: %s', (_name, saved) => {
    const { question, draft, heading } = buildValueChangeQuestion(buildPackageDetails('ring@0.17.8', { answers: [saved] }), 'contents', 'bin/ring', nameOf);
    expect(question.kind).toEqual(saved.displayed_question!.kind);
    expect(heading).toMatch(/ring|disk\.img/);
    expect(getOpenQuestionChoices(question).map(({ choice }) => choice)).toContain(draft.choice);
    expect(saveAnswersFromQuestion(question, draft)).toEqual([{ package: 'ring@0.17.8', field: 'contents', question: 'bin/ring', value: saved.full_typed_value }]);
  });

  it('opens with the saved reason', () => {
    const saved = { ...contentsAnswer({ type: 'unknown_lock_file' }, { type: 'lists_no_packages' }, 'lists_no_packages'), reason: 'Only settings' };
    const { question, draft } = buildValueChangeQuestion(buildPackageDetails('ring@0.17.8', { answers: [saved] }), 'contents', 'bin/ring', nameOf);
    expect(saveAnswersFromQuestion(question, draft)[0]).toMatchObject({ value: 'lists_no_packages', reason: 'Only settings' });
  });

  it('offers another upload after an uploaded SBOM and only what the question allows', () => {
    const upload = contentsAnswer({ type: 'program_without_package_list' }, { type: 'uploaded_sbom', package_count: 4 });
    const { draft } = buildValueChangeQuestion(buildPackageDetails('ring@0.17.8', { answers: [upload] }), 'contents', 'bin/ring', nameOf);
    expect(draft).toMatchObject({ choice: 'upload_sbom', file: null });
    const libraries = contentsAnswer({ type: 'static_libraries_linked', libraries: ['zlib'], unreadable_libraries: [] }, { type: 'libraries', names: [] }, { libraries: [] });
    const { question } = buildValueChangeQuestion(buildPackageDetails('ring@0.17.8', { answers: [libraries] }), 'contents', 'bin/ring', nameOf);
    expect(getOpenQuestionChoices(question).map(({ choice }) => choice)).toEqual(['libraries', 'no_libraries']);
  });

  it('sends the question of the answer that is shown', () => {
    const moved = contentsAnswer({ type: 'program_without_package_list' }, { type: 'no_other_packages' }, 'no_other_packages', { question: 'bin/ring-cli' });
    const { question } = buildValueChangeQuestion(buildPackageDetails('ring@0.17.8', { answers: [moved] }), 'contents', 'bin/ring', nameOf);
    expect(question.question).toBe('bin/ring-cli');
  });

  it('changes the license of the product', () => {
    const change = buildLicenseChangeQuestion({ product_license: 'MIT', release_scope: { type: 'this_release_and_later', below_version: null } }, nameOf);
    expect(change.heading).toBe('Product license');
    expect(change.draft).toMatchObject({ choice: 'license', license: 'MIT' });
  });
});
