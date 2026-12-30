/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { EntryPointSummary, FailedAttributeSummary } from '@core/models';

type Row =
  | { kind: 'build'; key: string; entry: EntryPointSummary }
  | { kind: 'failed'; key: string; failure: FailedAttributeSummary }
  | { kind: 'skipped'; key: string; attribute: string };

export type EntryPointRow = Row & { label: string };

interface Member {
  row: Row;
  path: string[];
}

export interface EntryPointGroup {
  title: string;
  rows: EntryPointRow[];
}

// Segments are dot-separated outside quotes, so `pkgs."x.y"` ends at `x.y`.
function attrSegments(attr: string): string[] {
  const parts = attr.match(/"[^"]*"|[^."]+/g) ?? [];
  const segments = parts.map((s) => s.replace(/^"|"$/g, '')).filter((s) => s.length > 0);
  return segments.length ? segments : [attr];
}

function headingOf(set: string): string {
  const words = set.replace(/([a-z0-9])([A-Z])/g, '$1 $2');
  return words.charAt(0).toUpperCase() + words.slice(1);
}

function isOtherSet(set: string): boolean {
  return /^others?$/i.test(set);
}

const nixSystemRegex = /^[a-z0-9_]+-(linux|darwin|freebsd|netbsd|openbsd|cygwin|windows)$/;

function pathWithinSet(attr: string, architecture?: string): { set: string; path: string[] } {
  const [set, ...rest] = attrSegments(attr);
  if (!rest.length) return { set, path: [set] };
  const isSystem = architecture ? rest[0] === architecture : nixSystemRegex.test(rest[0]);
  const path = rest.length > 1 && isSystem ? rest.slice(1) : rest;
  return { set, path };
}

export function getEntryPointShortName(attr: string): string {
  return pathWithinSet(attr).path.join('.');
}

export function getEntryPointParentPath(attr: string): string {
  const segments = attrSegments(attr);
  return segments.slice(0, segments.length - pathWithinSet(attr).path.length).join('.');
}

function sharedTailLength(paths: string[][]): number {
  const shortest = Math.min(...paths.map((p) => p.length));
  let tail = 0;
  while (tail < shortest - 1 && paths.every((p) => p.at(-1 - tail) === paths[0].at(-1 - tail))) tail++;
  return tail;
}

export function groupEntryPoints(
  entryPoints: EntryPointSummary[],
  failed: FailedAttributeSummary[] = [],
  skipped: string[] = [],
): EntryPointGroup[] {
  const sets = new Map<string, Member[]>();
  const add = (attr: string, architecture: string | undefined, row: Row) => {
    const { set, path } = pathWithinSet(attr, architecture);
    const members = sets.get(set);
    if (members) members.push({ row, path });
    else sets.set(set, [{ row, path }]);
  };
  for (const failure of failed) add(failure.eval, undefined, { kind: 'failed', key: `failed:${failure.eval}`, failure });
  for (const entry of entryPoints) add(entry.eval, entry.architecture, { kind: 'build', key: entry.id, entry });
  for (const attribute of skipped) add(attribute, undefined, { kind: 'skipped', key: `skipped:${attribute}`, attribute });

  const ranked = [...sets].map(([set, members]) => {
    const rows = [...members].sort((a, b) => packageRowRank(a.row) - packageRowRank(b.row));
    return { set, rows, rank: packageRowRank(rows[0].row) };
  });
  return ranked
    .sort((a, b) => a.rank - b.rank || Number(isOtherSet(a.set)) - Number(isOtherSet(b.set)))
    .map(({ set, rows }) => {
      const tail = sharedTail(rows);
      return {
        title: headingOf(set),
        rows: rows.map(({ row, path }) => ({ ...row, label: withoutTail(path, tail).join('.') })),
      };
    });
}

function packageRowRank(row: Row): number {
  if (row.kind === 'failed') return 0;
  if (row.kind === 'skipped') return 3;
  switch (row.entry.build_status) {
    case 'FailedPermanent':
    case 'FailedTimeout':
      return 0;
    case 'DependencyFailed':
      return 1;
    case 'Building':
      return 2;
    default:
      return 3;
  }
}

// A failure can stop partway down the path, so built rows alone decide the shared tail.
function sharedTail(members: Member[]): string[] {
  const built = members.filter((m) => m.row.kind === 'build');
  const basis = built.length > 1 ? built : members;
  if (basis.length < 2) return [];
  const length = sharedTailLength(basis.map((m) => m.path));
  return length ? basis[0].path.slice(-length) : [];
}

function withoutTail(path: string[], tail: string[]): string[] {
  const start = path.length - tail.length;
  const ends = tail.length > 0 && start > 0 && !tail.some((seg, i) => path[start + i] !== seg);
  return ends ? path.slice(0, start) : path;
}
