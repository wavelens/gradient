/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { OpenQuestion } from '@core/models';
import { getQuestionKey } from './open-sbom-questions-by-kind';

export interface BuildQuestions {
  evaluation: string | null;
  allPackagesRead: boolean;
  packageIds: ReadonlySet<string>;
  questions: ReadonlyMap<string, OpenQuestion>;
  nameOf: (id: string) => string;
  versionOf: (id: string) => string;
}

export function createQuestionKeyMapper(older: BuildQuestions | null, newer: BuildQuestions): (key: string) => string | null {
  if (!older || !newer.allPackagesRead || older.evaluation === newer.evaluation) return (key) => key;
  const newIds = goneToNewPackageIds(older.packageIds, newer.packageIds);
  return (key) => {
    if (newer.questions.has(key)) return key;
    const question = older.questions.get(key);
    const newId = question && newIds.get(question.package);
    const newKey = newId && getQuestionKey({ ...question, package: newId });
    return newKey && newer.questions.has(newKey) ? newKey : null;
  };
}

export function packagesNotTickedInOlderBuild(older: BuildQuestions, newer: BuildQuestions, key: string, newKey: string, untickedPackages: readonly string[]): string[] {
  const newIds = goneToNewPackageIds(older.packageIds, newer.packageIds);
  const offered = older.questions.get(key)?.same_license_file ?? [];
  const ticked = new Set(offered.filter((id) => !untickedPackages.includes(id)).map((id) => newIds.get(id) ?? id));
  return (newer.questions.get(newKey)?.same_license_file ?? []).filter((id) => !ticked.has(id));
}

function goneToNewPackageIds(older: ReadonlySet<string>, newer: ReadonlySet<string>): Map<string, string> {
  const gone = groupByPackage([...older].filter((id) => !newer.has(id)));
  const added = groupByPackage([...newer].filter((id) => !older.has(id)));
  return new Map([...gone].flatMap(([name, ids]) => {
    const newIds = added.get(name) ?? [];
    return ids.length === 1 && newIds.length === 1 ? [[ids[0], newIds[0]] as const] : [];
  }));
}

function groupByPackage(ids: readonly string[]): Map<string, string[]> {
  const groups = new Map<string, string[]>();
  for (const id of ids) {
    const name = removePackageVersion(id);
    groups.set(name, [...(groups.get(name) ?? []), id]);
  }
  return groups;
}

function removePackageVersion(id: string): string {
  return id.replace(/([^:])@[^@]*$/, '$1');
}
