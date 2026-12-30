/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { OpenQuestion } from '@core/models';
import { getQuestionKey } from './open-sbom-questions-by-kind';
import { type BuildQuestions, createQuestionKeyMapper, packagesNotTickedInOlderBuild } from './questions-of-newer-build';
import { buildOpenQuestion } from './sbom-page.testing';

const ring = (version: string, ecosystem = 'cargo') => `${ecosystem}:ring@${version}`;
const license = (id: string, fields: Partial<OpenQuestion> = {}) => buildOpenQuestion({ package: id, field: 'license', ...fields });
const lockFile = (id: string, file: string) => buildOpenQuestion({ package: id, field: 'contents', question: file, file });

function build(evaluation: string, questions: OpenQuestion[], packages: string[] = [], fields: Partial<BuildQuestions> = {}): BuildQuestions {
  return {
    evaluation,
    allPackagesRead: true,
    packageIds: new Set([...questions.map(({ package: id }) => id), ...packages]),
    questions: new Map(questions.map((question) => [getQuestionKey(question), question])),
    nameOf: (id) => id,
    versionOf: () => '',
    ...fields,
  };
}

const newerKeyOf = (older: BuildQuestions | null, newer: BuildQuestions, question: OpenQuestion) => createQuestionKeyMapper(older, newer)(getQuestionKey(question));

describe('createQuestionKeyMapper', () => {
  it.each<[string, OpenQuestion[], BuildQuestions, OpenQuestion]>([
    ['the newer version of the package', [license(ring('1'))], build('e2', [license(ring('2')), license('cargo:zlib@1')]), license(ring('2'))],
    ['the same version if it is still open', [license(ring('1'))], build('e2', [license(ring('1')), license(ring('2'))]), license(ring('1'))],
    ['the same file of the newer version', [lockFile(ring('1'), 'a.lock')], build('e2', [lockFile(ring('2'), 'b.lock'), lockFile(ring('2'), 'a.lock')]), lockFile(ring('2'), 'a.lock')],
    ['the new version next to one that stays', [license(ring('1')), license(ring('7'))], build('e2', [license(ring('2')), license(ring('7'))]), license(ring('2'))],
    ['a version with a store hash', [license('nix:openssl@3#aaaaaaaa')], build('e2', [license('nix:openssl@4')]), license('nix:openssl@4')],
    ['a package with a scope', [license('npm:@types/node@1')], build('e2', [license('npm:@types/node@2')]), license('npm:@types/node@2')],
  ])('finds %s', (_name, older, newer, expected) => {
    expect(newerKeyOf(build('e1', older), newer, older[0])).toBe(getQuestionKey(expected));
  });

  it.each<[string, OpenQuestion[], BuildQuestions]>([
    ['another file', [lockFile(ring('1'), 'a.lock')], build('e2', [lockFile(ring('2'), 'b.lock')])],
    ['another field', [license(ring('1'))], build('e2', [buildOpenQuestion({ package: ring('2'), field: 'creator' })])],
    ['the same name in another ecosystem', [license(ring('1', 'nix'))], build('e2', [license(ring('2'))])],
    ['another package with a scope and no version', [license('npm:@types/node')], build('e2', [license('npm:@types/react')])],
    ['another version when its own is still in the build', [license(ring('1'))], build('e2', [license(ring('2'))], [ring('1')])],
    ['one of two new versions', [license(ring('1'))], build('e2', [license(ring('2')), license(ring('3'))])],
    ['one of two new versions when the other has no question', [license(ring('1'))], build('e2', [license(ring('2'))], [ring('3')])],
    ['one version that replaces two', [license(ring('1')), license(ring('2'))], build('e2', [license(ring('3'))])],
  ])('does not find %s', (_name, older, newer) => {
    expect(newerKeyOf(build('e1', older), newer, older[0])).toBeNull();
  });

  it('does not find one version that replaces two when the other had no question', () => {
    expect(newerKeyOf(build('e1', [license(ring('1'))], [ring('2')]), build('e2', [license(ring('3'))]), license(ring('1')))).toBeNull();
  });

  it.each<[string, BuildQuestions | null, BuildQuestions]>([
    ['in the same build', build('e2', [license(ring('1'))]), build('e2', [license(ring('2'))])],
    ['before the first build', null, build('e2', [license(ring('2'))])],
    ['until all packages are read', build('e1', [license(ring('1'))]), build('e2', [license(ring('2'))], [], { allPackagesRead: false })],
  ])('changes nothing %s', (_name, older, newer) => {
    expect(newerKeyOf(older, newer, license(ring('1')))).toBe(getQuestionKey(license(ring('1'))));
  });
});

describe('packagesNotTickedInOlderBuild', () => {
  it('returns packages without a tick and packages that nobody has seen', () => {
    const older = license(ring('1'), { same_license_file: ['cargo:hyper@1', 'cargo:zlib@1', 'cargo:gateway@1'] });
    const newer = license(ring('2'), { same_license_file: ['cargo:hyper@2', 'cargo:zlib@2', 'cargo:gateway@1', 'nix:zlib@2'] });
    const packages = (question: OpenQuestion) => question.same_license_file;
    expect(packagesNotTickedInOlderBuild(
      build('e1', [older], packages(older)), build('e2', [newer], packages(newer)), getQuestionKey(older), getQuestionKey(newer), ['cargo:hyper@1'],
    )).toEqual(['cargo:hyper@2', 'nix:zlib@2']);
  });
});
