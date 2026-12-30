/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { PublicPackageValues } from './open-sbom-questions-by-kind';
import { readReleaseLookupResults, saveReleaseLookupResults } from './public-package-lookup-session-storage';

const found = new Map<string, PublicPackageValues>([['zlib@1.3', { license: 'Zlib', creator: 'madler', creator_repository: 'github.com/madler/zlib' }]]);

describe('stored results of Look up public packages', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    sessionStorage.clear();
  });

  it('belong to one state of one release', () => {
    saveReleaseLookupResults('r1', 'k1', found);
    expect(readReleaseLookupResults('r1', 'k1')).toEqual(found);
    expect(readReleaseLookupResults('r1', 'k2').size).toBe(0);
    expect(readReleaseLookupResults('r2', 'k1').size).toBe(0);
  });

  it('are removed when no result is left', () => {
    saveReleaseLookupResults('r1', 'k1', found);
    saveReleaseLookupResults('r1', 'k1', new Map());
    expect(sessionStorage.length).toBe(0);
  });

  it('do not contain packages without a license and a creator', () => {
    saveReleaseLookupResults('r1', 'k1', new Map<string, PublicPackageValues>([...found, ['ring@0.17.8', {}], ['hyper@1.4.1', { license: null, creator: null, creator_repository: 'github.com/hyperium/hyper' }]]));
    expect(readReleaseLookupResults('r1', 'k1')).toEqual(found);
    saveReleaseLookupResults('r1', 'k1', new Map([['ring@0.17.8', {}]]));
    expect(sessionStorage.length).toBe(0);
  });

  it.each([
    '{not json',
    'null',
    '{"releaseStateKey":"k1"}',
    '{"releaseStateKey":"k1","results":[["zlib@1.3",{"license":7}],["zlib@1.3",null],3]}',
    '{"releaseStateKey":"k1","results":[["zlib@1.3",{}]]}',
  ])('ignore the broken value %s', (broken) => {
    saveReleaseLookupResults('r1', 'k1', found);
    sessionStorage.setItem(sessionStorage.key(0)!, broken);
    expect(readReleaseLookupResults('r1', 'k1').size).toBe(0);
  });

  it('are optional, a full or blocked storage throws nothing', () => {
    const blocked = () => {
      throw new DOMException('blocked', 'SecurityError');
    };
    for (const method of ['setItem', 'getItem', 'removeItem'] as const) vi.spyOn(Storage.prototype, method).mockImplementation(blocked);
    expect(() => saveReleaseLookupResults('r1', 'k1', found)).not.toThrow();
    expect(() => saveReleaseLookupResults('r1', 'k1', new Map())).not.toThrow();
    expect(readReleaseLookupResults('r1', 'k1').size).toBe(0);
  });
});
