/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { describe, expect, it } from 'vitest';
import type { AnswerScope } from '@core/models';
import { getReleaseScopeText, getSavedAnswerScopeText } from './answer-scope';

const releasesByVersion = [...['1.2', '1.3', '1.4'].map((version) => ({ id: version, version })), { id: 'next', version: null }];
const later = (belowVersion: string | null): AnswerScope => ({ type: 'this_release_and_later', below_version: belowVersion });

describe('getReleaseScopeText', () => {
  // The same cases are in `answer_releases.rs`, where the server stores the answer and reads the history.
  it.each<[string, string[], string | null, (string | null)[]]>([
    ['1.2', ['1.3'], '1.4', []],
    ['1.2', ['1.4'], '1.3', ['1.4', null]],
    ['1.2', ['1.4', '1.3'], null, []],
    ['1.2', ['next'], '1.3', [null]],
    ['1.3', ['1.2'], '1.4', ['1.2']],
    ['1.4', ['1.2'], null, ['1.2']],
    ['next', ['1.2'], null, ['1.2']],
    ['next', ['1.4', '1.3'], null, ['1.3', '1.4']],
  ])('an answer of %s with %j ticked has the text of its history entry', (release, ticked, belowVersion, others) => {
    const before = getReleaseScopeText(later('1.3'), { release, releasesByVersion }, ticked);
    expect(before).toBe(getSavedAnswerScopeText({ release_scope: later(belowVersion), other_releases: others }));
  });

  it('names the next release that also gets the answers of the highest version', () => {
    const text = getReleaseScopeText(later('1.3'), { release: '1.2', releasesByVersion }, ['1.4']);
    expect(text).toBe('This release and later versions below 1.3, also 1.4 and the next release');
  });

  it('uses the releases of the server without a tick and for answers of all products', () => {
    const own = { release: '1.2', releasesByVersion };
    expect(getReleaseScopeText(later('1.3'), own, [])).toBe('This release and later versions below 1.3');
    expect(getReleaseScopeText({ type: 'all_products' }, own, ['1.4'])).toBe('All products of this project');
  });
});
