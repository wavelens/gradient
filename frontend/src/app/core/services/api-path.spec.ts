/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { InvalidApiPathError, apiPath, appendQueryParams } from './api-path';

describe('apiPath', () => {
  it('keeps usual names as they are', () => {
    expect(String(apiPath`tasks/${'acme'}/${'web-app_2.0'}/details`)).toBe('tasks/acme/web-app_2.0/details');
  });

  it.each([
    ['../../q/public', 'caches/..%2F..%2Fq%2Fpublic/public'],
    ['a?x=', 'caches/a%3Fx%3D/public'],
    ['a#b', 'caches/a%23b/public'],
  ])('keeps "%s" inside its own segment', (name, path) => {
    expect(String(apiPath`caches/${name}/public`)).toBe(path);
  });

  it.each(['', '.', '..'])('refuses "%s" as a segment', (name) => {
    expect(() => apiPath`caches/${name}/public`).toThrow(InvalidApiPathError);
  });

  it('accepts dots and empty values in the query', () => {
    expect(String(apiPath`search?q=${'..'}&limit=${5}`)).toBe('search?q=..&limit=5');
    expect(String(apiPath`search?q=${''}`)).toBe('search?q=');
  });

  it('extends another path without a second encoding', () => {
    const notices = apiPath`projects/${'a b'}/notices`;
    expect(String(apiPath`${notices}/${'id'}`)).toBe('projects/a%20b/notices/id');
  });
});

describe('appendQueryParams', () => {
  it('leaves out missing values and encodes the others', () => {
    expect(String(appendQueryParams(apiPath`evals`, { limit: 0, before: undefined, search: 'a&b', after: null }))).toBe('evals?limit=0&search=a%26b');
  });

  it('continues an existing query', () => {
    expect(String(appendQueryParams(apiPath`evals?page=${1}`, { search: 'x' }))).toBe('evals?page=1&search=x');
  });

  it('repeats the name for each value of a list', () => {
    expect(String(appendQueryParams(apiPath`tag-builds`, { pattern: ['v*', '!*-rc*'] }))).toBe('tag-builds?pattern=v*&pattern=!*-rc*');
    expect(String(appendQueryParams(apiPath`tag-builds`, { pattern: [] }))).toBe('tag-builds');
  });

  it('returns the path when no value is set', () => {
    expect(String(appendQueryParams(apiPath`evals`, { search: undefined }))).toBe('evals');
  });
});
