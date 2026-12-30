/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { LicenseExpressionCount, PackageRow } from '@core/models';

export interface LicenseBarPart {
  label: string;
  packages: number;
  pct: number;
  color: string;
  expressions: ReadonlySet<string>;
}

const categorySeriesColorTokenNames = ['--gr-chart-category-1', '--gr-chart-category-2', '--gr-chart-category-3', '--gr-chart-category-4'] as const;
const otherColor = 'var(--gr-chart-other)';
const missingColor = 'var(--gr-chart-no-license)';

const bySize = (a: LicenseExpressionCount, b: LicenseExpressionCount) => b.packages - a.packages || a.expression.localeCompare(b.expression);

export function fillFreeLicenseParts(known: readonly (string | null)[], licenses: readonly LicenseExpressionCount[]): (string | null)[] {
  const expressions = [...licenses].sort(bySize).map(({ expression }) => expression);
  const others = expressions.filter((expression) => !known.includes(expression));
  return categorySeriesColorTokenNames.map((_, index) => expressions.find((expression) => expression === known[index]) ?? others.shift() ?? null);
}

export function toLicenseParts(licenses: readonly LicenseExpressionCount[], withoutLicense: number, barColorLicenses: readonly (string | null)[]): LicenseBarPart[] {
  const sorted = [...licenses].sort(bySize);
  const shown = sorted.filter(({ expression }) => barColorLicenses.includes(expression));
  const others = sorted.filter(({ expression }) => !barColorLicenses.includes(expression));
  const count = (counted: readonly LicenseExpressionCount[]) => counted.reduce((sum, { packages }) => sum + packages, 0);
  const total = count(licenses) + withoutLicense;
  const part = (label: string, packages: number, color: string, expressions: readonly string[]): LicenseBarPart => ({
    label, packages, color, pct: (packages / total) * 100, expressions: new Set(expressions),
  });
  return [
    ...shown.map(({ expression, packages }) => part(expression, packages, `var(${categorySeriesColorTokenNames[barColorLicenses.indexOf(expression)]})`, [expression])),
    ...(others.length ? [part('Other', count(others), otherColor, others.map(({ expression }) => expression))] : []),
    ...(withoutLicense ? [part('No license', withoutLicense, missingColor, [])] : []),
  ];
}

export function countPackagesWithoutLicense(packages: readonly PackageRow[]): number {
  return packages.filter(({ license, delivered }) => !license && delivered).length;
}

export function hasLicenseOfPart({ license, delivered }: PackageRow, { expressions }: LicenseBarPart): boolean {
  return license ? expressions.has(license) : delivered && !expressions.size;
}
