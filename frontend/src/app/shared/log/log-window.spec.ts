/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { describe, it, expect } from 'vitest';
import { appendLogChunkToSplitLines, parseLineFragment, windowAround, searchLines, shortenLogLine, splitLogLines } from './log-window';

describe('appendLogChunkToSplitLines', () => {
  it('Split each appended chunk the same way as the whole log and finish the line that the previous chunk left open.', () => {
    const chunks = ['a\npa', 'rt\r\nb', '\rc\n', '', 'tail'];
    let state = { finished: [] as string[], unfinished: '', lines: [] as string[] };
    let text = '';
    for (const chunk of chunks) {
      state = appendLogChunkToSplitLines(state.finished, state.unfinished, chunk);
      text += chunk;
      expect(state.lines).toEqual(splitLogLines(text));
    }
  });
});

describe('splitLogLines', () => {
  it('keeps blank lines and drops only the end of the final newline', () => {
    expect(splitLogLines('a\n\nb\n')).toEqual(['a', '', 'b']);
    expect(splitLogLines('a\npartial')).toEqual(['a', 'partial']);
    expect(splitLogLines('')).toEqual([]);
  });

  it('shows a line rewritten by carriage returns as the terminal ends up showing it', () => {
    expect(splitLogLines('a\r\nb\r\n')).toEqual(['a', 'b']);
    expect(splitLogLines('\x1b[M\rpkg 1\x1b[M\rpkg 2\ndone\r')).toEqual(['pkg 2', 'done']);
  });
});

describe('long log lines', () => {
  it('splits a line of many carriage returns without searching it again from each one', () => {
    const started = performance.now();
    expect(splitLogLines('\r'.repeat(300_000) + 'x')).toEqual(['x']);
    expect(splitLogLines('x' + '\r'.repeat(300_000))).toEqual(['x']);
    expect(performance.now() - started).toBeLessThan(1000);
  });

  it('cuts a line for display and says how much is hidden', () => {
    expect(shortenLogLine('short')).toBe('short');
    expect(shortenLogLine('x'.repeat(20_005))).toBe(`${'x'.repeat(20_000)}… (5 more characters)`);
  });
});

describe('parseLineFragment', () => {
  it('parses #L style fragments', () => {
    expect(parseLineFragment('L1234')).toBe(1234);
    expect(parseLineFragment('42')).toBe(42);
  });
  it('rejects garbage and non-positive', () => {
    expect(parseLineFragment('foo')).toBeNull();
    expect(parseLineFragment('0')).toBeNull();
    expect(parseLineFragment(null)).toBeNull();
  });
});

describe('windowAround', () => {
  it('centres and clamps to bounds', () => {
    expect(windowAround(1000, 500, 100)).toEqual({ start: 450, end: 549 });
    expect(windowAround(1000, 1, 100)).toEqual({ start: 1, end: 100 });
    expect(windowAround(1000, 1000, 100)).toEqual({ start: 901, end: 1000 });
  });
  it('handles empty logs', () => {
    expect(windowAround(0, 1, 100)).toEqual({ start: 1, end: 0 });
  });
});

describe('searchLines', () => {
  it('finds a streamed line case-insensitively, numbered from 1', () => {
    const hits = searchLines(['building', 'Error: boom', 'done', 'another error'], 'error');
    expect(hits.map(h => h.line_number)).toEqual([2, 4]);
    expect(hits[0].preview).toBe('Error: boom');
  });

  it('matches the text a reader sees, not the colour codes around it', () => {
    expect(searchLines(['\x1b[31mfail\x1b[0med'], 'failed')).toHaveLength(1);
  });
});
