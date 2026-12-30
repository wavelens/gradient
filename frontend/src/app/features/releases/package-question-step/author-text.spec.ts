/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { describe, expect, it } from 'vitest';
import { joinAuthorNameAndAddress, splitAuthorText } from './author-text';

describe('author of a typed package', () => {
  it.each([
    ['PostgreSQL <https://www.postgresql.org>', 'PostgreSQL', 'https://www.postgresql.org'],
    ['"Acme, Inc." <info@acme.example>', 'Acme, Inc.', 'info@acme.example'],
    ['info@acme.example', '', 'info@acme.example'],
    ['PostgreSQL', 'PostgreSQL', ''],
  ])('%s is read and written unchanged', (author, name, address) => {
    expect(splitAuthorText(author)).toEqual({ name, address });
    expect(joinAuthorNameAndAddress({ name, address })).toBe(author);
  });

  it('the first author with an address is used and no text is no author', () => {
    expect(splitAuthorText('Ann, Bob <bob@acme.example>, Carl <carl@acme.example>')).toEqual({ name: 'Bob', address: 'bob@acme.example' });
    expect(splitAuthorText('')).toEqual({ name: '', address: '' });
    expect(joinAuthorNameAndAddress({ name: ' ', address: '' })).toBeNull();
  });
});
