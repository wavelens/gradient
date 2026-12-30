/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { HistoryAnswer } from '@core/models';
import { buildDefaultSavedAnswerGroup } from '../sbom-page.testing';
import { mergeAnswerGroups, summarizeAnswerRow } from './answer-group-texts';

const license = (name: string, text = 'MIT'): HistoryAnswer => ({ package: `cargo:${name}`, field: 'license', question: null, value: { type: 'text', text }, reason: null });
const nameOf = (id: string) => (id === 'product' ? 'gateway' : id);

describe('summarizeAnswerRow', () => {
  it('names field, value and package of a single answer', () => {
    expect(summarizeAnswerRow({ answers: [license('ring')] }, nameOf)).toEqual({ title: 'License: MIT', packages: 'ring', reason: null });
  });

  it('one row for the same value of many packages', () => {
    const answers = ['ring', 'hyper', 'tokio', 'zlib'].map((name) => license(name));
    expect(summarizeAnswerRow({ answers }, nameOf)).toMatchObject({ title: 'License: MIT', packages: 'ring, hyper and 2 more' });
  });

  it('different values and different fields are counted', () => {
    expect(summarizeAnswerRow({ answers: [license('ring'), license('hyper', 'Apache-2.0')] }, nameOf)).toMatchObject({ title: 'License: 2 answers', packages: 'ring and hyper' });
    const creator: HistoryAnswer = { ...license('ring'), field: 'creator' };
    expect(summarizeAnswerRow({ answers: [license('ring'), creator] }, nameOf)).toMatchObject({ title: '2 answers', packages: 'ring' });
  });

  it('shows the product name and the reason', () => {
    const answers: HistoryAnswer[] = [{ package: 'product', field: 'license', question: null, value: { type: 'text', text: 'MIT' }, reason: 'Decided in March' }];
    expect(summarizeAnswerRow({ answers }, nameOf)).toEqual({ title: 'License: MIT', packages: 'gateway', reason: 'Decided in March' });
  });
});

describe('mergeAnswerGroups', () => {
  const groups = (...ids: string[]) => ids.map((id) => buildDefaultSavedAnswerGroup({ answer_group_id: id }));

  it('keeps older answers that were loaded before', () => {
    expect(mergeAnswerGroups(groups('d', 'c', 'b'), groups('c', 'b', 'a')).map(({ answer_group_id: id }) => id)).toEqual(['d', 'c', 'b', 'a']);
  });

  it('starts over when a gap could be between them', () => {
    expect(mergeAnswerGroups(groups('f', 'e'), groups('b', 'a')).map(({ answer_group_id: id }) => id)).toEqual(['f', 'e']);
  });
});
