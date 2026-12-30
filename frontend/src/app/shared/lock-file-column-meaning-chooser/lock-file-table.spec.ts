/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { TextLockReadSettings } from '@core/models';
import { getColumnSaveError, splitLockFileRow } from './lock-file-table';

const settings = (fields: Partial<TextLockReadSettings> = {}): TextLockReadSettings => ({
  separator: { text: '|' },
  columns: ['name', 'version', 'license'],
  comment_prefixes: ['#'],
  dependency_line_prefix: '->',
  ecosystem: null,
  without_versions: false,
  ...fields,
});

describe('splitLockFileRow', () => {
  it('splits by text and by spaces and respects quotes', () => {
    expect(splitLockFileRow('zlib | 1.3 | Zlib', 1, settings(), []).cells).toEqual(['zlib', '1.3', 'Zlib']);
    expect(splitLockFileRow('"a | b" | 1.3', 1, settings(), []).cells).toEqual(['a | b', '1.3']);
    expect(splitLockFileRow('"say ""hi""" | 1', 1, settings(), []).cells).toEqual(['say "hi"', '1']);
    expect(splitLockFileRow('  zlib   1.3 ', 1, settings({ separator: 'whitespace', columns: ['name', 'version'] }), []).cells).toEqual(['zlib', '1.3']);
  });

  it('joins further cells only into a last column with free text', () => {
    const spaces = settings({ separator: 'whitespace', columns: ['name', 'version', 'license'] });
    expect(splitLockFileRow('zlib 1.3 MIT OR ISC', 1, spaces, []).cells).toEqual(['zlib', '1.3', 'MIT OR ISC']);
    expect(splitLockFileRow('zlib 1.3 x', 1, { ...spaces, columns: ['name', 'version'] }, []).cells).toEqual(['zlib', '1.3', 'x']);
    expect(splitLockFileRow('zlib 1.3 a b', 1, { ...spaces, columns: ['name', 'version', 'ignore'] }, []).cells).toEqual(['zlib', '1.3', 'a', 'b']);
  });

  it('tells comments, dependencies, unread lines and packages apart', () => {
    const kindOf = (line: string, unread: number[] = []) => splitLockFileRow(line, 3, settings(), unread).kind;
    expect(kindOf('# comment')).toBe('comment');
    expect(kindOf('-> openssl')).toBe('dependency');
    expect(kindOf('zlib | 1.3', [3])).toBe('unread');
    expect(kindOf('zlib | 1.3')).toBe('package');
    expect(kindOf('   ')).toBe('comment');
  });
});

describe('getColumnSaveError', () => {
  it('cannot be saved without name and version, or This file has no versions', () => {
    expect(getColumnSaveError(settings())).toBeNull();
    expect(getColumnSaveError(settings({ columns: ['ignore', 'version'] }))).toBe('Choose which column is the name');
    expect(getColumnSaveError(settings({ columns: ['name'] }))).toBe('Choose which column is the version');
    expect(getColumnSaveError(settings({ columns: ['name'], without_versions: true }))).toBeNull();
    expect(getColumnSaveError(settings({ columns: [{ name_and_version: { separator: '@' } }] }))).toBeNull();
  });

  it('asks for empty separators', () => {
    expect(getColumnSaveError(settings({ separator: { text: '' } }))).toBe('Enter what separates the columns');
    expect(getColumnSaveError(settings({ columns: [{ name_and_version: { separator: '' } }] }))).toBe('Enter what stands between name and version');
  });
});
