/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { LogSearchHit } from '@core/models';
import { anyTerminalEscapeSequencePattern } from './ansi';

// Nix strips carriage returns from build logs; exec jobs pass the guest output through untouched.
function lastRewrite(line: string): string {
  let end = line.length;
  while (line[end - 1] === '\r') end--;
  return line.slice(end === 0 ? 0 : line.lastIndexOf('\r', end - 1) + 1, end);
}

const maxLogLineChars = 20_000;

export function shortenLogLine(line: string): string {
  const hidden = line.length - maxLogLineChars;
  return hidden > 0 ? `${line.slice(0, maxLogLineChars)}… (${hidden} more characters)` : line;
}

export function splitLogLines(text: string): string[] {
  const lines = text.split('\n');
  if (lines.length > 0 && lines[lines.length - 1] === '') lines.pop();
  return lines.map(lastRewrite);
}

export function appendLogChunkToSplitLines(
  finished: readonly string[],
  unfinished: string,
  chunk: string,
): { finished: string[]; unfinished: string; lines: string[] } {
  const pieces = (unfinished + chunk).split('\n');
  const rest = pieces.pop() ?? '';
  const all = [...finished, ...pieces.map(lastRewrite)];
  return { finished: all, unfinished: rest, lines: rest ? [...all, lastRewrite(rest)] : all };
}

export function parseLineFragment(fragment: string | null | undefined): number | null {
  if (!fragment) return null;
  const m = /^L?(\d+)$/i.exec(fragment.trim());
  if (!m) return null;
  const n = Number(m[1]);
  return Number.isFinite(n) && n > 0 ? n : null;
}

export function windowAround(
  totalLines: number,
  targetLine: number,
  windowSize: number,
): { start: number; end: number } {
  if (totalLines <= 0) return { start: 1, end: 0 };
  const half = Math.floor(windowSize / 2);
  let start = Math.max(1, targetLine - half);
  const end = Math.min(totalLines, start + windowSize - 1);
  start = Math.max(1, end - windowSize + 1);
  return { start, end };
}

export function removeAnsiEscapeSequences(text: string): string {
  return text.replace(anyTerminalEscapeSequencePattern, '');
}

export function searchLines(lines: readonly string[], query: string): LogSearchHit[] {
  const needle = query.toLowerCase();
  const hits: LogSearchHit[] = [];
  lines.forEach((line, i) => {
    const text = removeAnsiEscapeSequences(line);
    if (text.toLowerCase().includes(needle)) {
      hits.push({ line_number: i + 1, chunk_index: 0, byte_offset: 0, preview: text });
    }
  });

  return hits;
}
