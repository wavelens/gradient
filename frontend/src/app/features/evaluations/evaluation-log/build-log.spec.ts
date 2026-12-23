/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ApiError } from '@core/services/api.service';
import { BuildLogStreamDecoder, searchLog } from './build-log';

describe('BuildLogStreamDecoder', () => {
  it('joins a JSON line split across two reads', () => {
    const decoder = new BuildLogStreamDecoder();
    const line = JSON.stringify('\u001b[1mbuilding\u001b[0m "foo"\n');
    expect(decoder.appendTextAndReturnCompletedLines(line.slice(0, 9))).toEqual([]);
    expect(decoder.appendTextAndReturnCompletedLines(`${line.slice(9)}\n`)).toEqual(['\u001b[1mbuilding\u001b[0m "foo"']);
  });

  it('joins a log line split across two JSON chunks', () => {
    const decoder = new BuildLogStreamDecoder();
    const read = `${JSON.stringify('one\ntw')}\n${JSON.stringify('o\nthree\n')}\n`;
    expect(decoder.appendTextAndReturnCompletedLines(read)).toEqual(['one', 'two', 'three']);
  });

  it('ignores keepalives and returns the last line without a newline at the end', () => {
    const decoder = new BuildLogStreamDecoder();
    expect(decoder.appendTextAndReturnCompletedLines(`""\n${JSON.stringify('done')}\n""\n`)).toEqual([]);
    expect(decoder.takeLastLogLineWithoutNewline()).toEqual(['done']);
    expect(decoder.takeLastLogLineWithoutNewline()).toEqual([]);
  });
});

describe('searchLog', () => {
  const hit = (line: number) => `${JSON.stringify({ line_number: line, chunk_index: 0, byte_offset: 0, preview: 'error' })}\n`;

  function answerWith(chunks: string[], status = 200): void {
    const body = new ReadableStream({
      start(controller) {
        chunks.forEach((chunk) => controller.enqueue(new TextEncoder().encode(chunk)));
        controller.close();
      },
    });
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(body, { status })));
  }

  const search = (onHits = vi.fn()) => searchLog('build', null, 'error', onHits, () => false);

  afterEach(() => vi.unstubAllGlobals());

  it('hands over the hits once per received chunk and returns the total', async () => {
    answerWith([hit(1) + hit(2), `${hit(3)}{"done":true,"total_matches":9}\n`]);
    const onHits = vi.fn();
    expect(await search(onHits)).toBe(9);
    expect(onHits.mock.calls.map(([hits]) => hits.length)).toEqual([2, 3]);
  });

  it('fails with the reason of the server for a refused search', async () => {
    answerWith(['{"error":true,"message":"Too many requests"}'], 429);
    await expect(search()).rejects.toEqual(new ApiError('Too many requests', 429));
  });

  it('fails for an answer that ends without its final frame', async () => {
    answerWith([hit(1)]);
    await expect(search()).rejects.toBeInstanceOf(ApiError);
  });
});
