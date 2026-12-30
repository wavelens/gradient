/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { LockColumnMeaning, LockFilePreview, TextLockReadSettings } from '@core/models';
import { plural } from '@shared/text';

const shownUnreadLineCount = 5;

export type LockColumnKey = Extract<LockColumnMeaning, string> | 'name_and_version';

export interface LockFileTableRow {
  number: number;
  kind: 'package' | 'unread' | 'dependency' | 'comment';
  text: string;
  cells: string[];
}

export function lockFileSummaryLine({ error, package_count: packageCount, unread_lines: unread }: LockFilePreview): string {
  if (error) return error;
  const lines = unread.slice(0, shownUnreadLineCount).map(String);
  if (unread.length > shownUnreadLineCount) lines.push(`${unread.length - shownUnreadLineCount} more`);
  const listed = new Intl.ListFormat('en-GB', { type: 'conjunction' }).format(lines);
  const unreadText = unread.length ? `${unread.length === 1 ? 'line' : 'lines'} ${listed} not read` : 'every line read';
  return `${plural(packageCount, 'package')} found, ${unreadText}`;
}

export function columnMeaningKey(meaning: LockColumnMeaning): LockColumnKey {
  return typeof meaning === 'string' ? meaning : 'name_and_version';
}

export function getColumnSaveError(settings: TextLockReadSettings): string | null {
  const { separator, columns } = settings;
  const keys = columns.map(columnMeaningKey);
  const joined = keys.includes('name_and_version');
  if (!joined && !keys.includes('name')) return 'Choose which column is the name';
  if (!joined && !keys.includes('version') && !settings.without_versions) return 'Choose which column is the version';
  if (separator !== 'whitespace' && !separator.text) return 'Enter what separates the columns';
  if (columns.some((column) => typeof column !== 'string' && !column.name_and_version.separator)) return 'Enter what stands between name and version';
  if (columns.length + (settings.comment_prefixes?.length ?? 0) > 100) return 'Use at most 100 columns and comment prefixes';
  return null;
}

/// Split rows the same way as the server reader (backend/gradient-sbom/src/lock_files/text.rs). The table and server view then match.
export function splitLockFileRow(line: string, number: number, settings: TextLockReadSettings, unreadLines: readonly number[]): LockFileTableRow {
  const prefixes = settings.comment_prefixes ?? [];
  const text = withoutTrailingComment(line, prefixes);
  const row = (kind: LockFileTableRow['kind'], cells: string[] = []): LockFileTableRow => ({ number, kind, text: line, cells });
  const unread = unreadLines.includes(number);
  if (!unread && isDependencyLine(line, settings)) return row('dependency');
  if (!unread && (!text.trim() || isLineBelowTableHeader(text))) return row('comment');
  return row(unread ? 'unread' : 'package', joinCellsOfLastColumn(splitQuotedRowCells(text, settings.separator), settings));
}

function joinCellsOfLastColumn(cells: string[], { columns, separator }: TextLockReadSettings): string[] {
  const last = columns.at(-1);
  if (cells.length <= columns.length || (last !== 'license' && last !== 'creator')) return cells;
  const rest = cells.slice(columns.length - 1).join(separator === 'whitespace' ? ' ' : separator.text);
  return [...cells.slice(0, columns.length - 1), rest];
}

function isDependencyLine(line: string, { comment_prefixes, dependency_line_prefix: prefix }: TextLockReadSettings): boolean {
  if (!prefix) return false;
  const trimmed = line.trim();
  const comment = Math.max(0, ...(comment_prefixes ?? []).filter((start) => trimmed.startsWith(start)).map(({ length }) => length));
  const [text, start] = prefix.trim() ? [trimmed, prefix.trim()] : [line, prefix];
  return prefix.length >= comment && text.startsWith(start) && !!text.slice(start.length).trim();
}

function withoutTrailingComment(line: string, prefixes: readonly string[]): string {
  const starts = prefixes.filter(Boolean).flatMap((prefix) => {
    for (let start = line.indexOf(prefix); start >= 0; start = line.indexOf(prefix, start + prefix.length)) {
      if (start === 0 || /\s/.test(line[start - 1])) return [start];
    }
    return [];
  });
  return line.slice(0, Math.min(line.length, ...starts));
}

function isLineBelowTableHeader(line: string): boolean {
  return (line.match(/[-=]/g)?.length ?? 0) >= 3 && /^[-=+:|\s]*$/.test(line);
}

function splitQuotedRowCells(line: string, separator: TextLockReadSettings['separator']): string[] {
  const byText = separator === 'whitespace' ? null : separator.text;
  if (byText === '') return [line.trim()];
  const trim = (text: string) => trimExcept(text, byText ?? '');
  const cells: string[] = [];
  let rest: string | null = line;
  while (rest !== null) {
    const text: string = trim(rest);
    if (!text && byText === null) break;
    const quoted = takeQuotedCell(text, byText, trim);
    if (quoted) {
      cells.push(quoted.cell);
      rest = quoted.rest;
      continue;
    }
    const end = byText === null ? text.search(/\s/) : text.indexOf(byText);
    cells.push(trim(end < 0 ? text : text.slice(0, end)));
    rest = end < 0 ? null : text.slice(end + (byText?.length ?? 1));
  }
  return cells;
}

function takeQuotedCell(text: string, byText: string | null, trim: (text: string) => string): { cell: string; rest: string | null } | null {
  const found = /^"((?:[^"]|"")*)"|^'((?:[^']|'')*)'/.exec(text);
  if (!found) return null;
  const quote = text[0];
  const cell = (found[1] ?? found[2]).trim().replaceAll(quote + quote, quote);
  const after = text.slice(found[0].length);
  if (!trim(after)) return { cell, rest: null };
  if (byText === null) return /^\s/.test(after) ? { cell, rest: after.slice(1) } : null;
  return trim(after).startsWith(byText) ? { cell, rest: trim(after).slice(byText.length) } : null;
}

function trimExcept(text: string, kept: string): string {
  const isTrimmed = (char: string) => /\s/.test(char) && !kept.includes(char);
  let start = 0;
  let end = text.length;
  while (start < end && isTrimmed(text[start])) start++;
  while (end > start && isTrimmed(text[end - 1])) end--;
  return text.slice(start, end);
}
