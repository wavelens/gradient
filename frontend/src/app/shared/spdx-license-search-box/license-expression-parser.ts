/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

export const scancodePrefix = 'LicenseRef-scancode-';

export interface KnownLicenses {
  licenses: Readonly<Record<string, string>>;
  exceptions: Readonly<Record<string, string>>;
  scancode: Readonly<Record<string, string>>;
  custom: readonly { license_ref: string; name: string }[];
}

export interface InvalidExpressionRange {
  start: number;
  end: number;
}

export interface LicenseSearchResult {
  id: string;
  name: string;
}

interface Token extends InvalidExpressionRange {
  text: string;
}

const operators = ['AND', 'OR', 'WITH'];
const idsByLowerCase = new WeakMap<object, Map<string, string>>();

function findId(names: Readonly<Record<string, string>>, id: string): string | undefined {
  let ids = idsByLowerCase.get(names);
  if (!ids) {
    ids = new Map(Object.keys(names).map((known) => [known.toLowerCase(), known]));
    idsByLowerCase.set(names, ids);
  }
  return ids.get(id.toLowerCase());
}

function findLicense(text: string, known: KnownLicenses): string | undefined {
  const custom = known.custom.find(({ license_ref }) => license_ref.toLowerCase() === text.toLowerCase());
  if (custom) return custom.license_ref;
  if (text.toLowerCase().startsWith(scancodePrefix.toLowerCase())) {
    const id = findId(known.scancode, text.slice(scancodePrefix.length));
    return id && `${scancodePrefix}${id}`;
  }
  const orLater = text.endsWith('+') ? '+' : '';
  const id = findId(known.licenses, orLater ? text.slice(0, -1) : text);
  return id && !(orLater && id.endsWith('-or-later')) ? `${id}${orLater}` : undefined;
}

export function normalizeLicenseExpression(text: string, known: KnownLicenses): { expression?: string; invalid?: InvalidExpressionRange } {
  const tokens: Token[] = [...text.matchAll(/[()]|[^\s()]+/g)].map((match) => ({ text: match[0], start: match.index, end: match.index + match[0].length }));
  if (!tokens.length) return {};

  const invalid = ({ start, end }: Token) => ({ invalid: { start, end } });
  const openParentheses: Token[] = [];
  let expression = '';
  let expected: 'license' | 'exception' | 'operator' = 'license';
  let mayHaveException = false;

  for (const token of tokens) {
    const operator = operators.find((name) => name === token.text.toUpperCase());
    if (expected === 'operator') {
      if (token.text === ')' && openParentheses.pop()) {
        expression += ')';
        mayHaveException = false;
      } else if (operator && (operator !== 'WITH' || mayHaveException)) {
        expression += ` ${operator} `;
        expected = operator === 'WITH' ? 'exception' : 'license';
      } else {
        return invalid(token);
      }
    } else if (expected === 'license' && token.text === '(') {
      openParentheses.push(token);
      expression += '(';
    } else {
      const id = expected === 'exception' ? findId(known.exceptions, token.text) : findLicense(token.text, known);
      if (!id) return invalid(token);
      expression += id;
      mayHaveException = expected === 'license';
      expected = 'operator';
    }
  }
  if (expected !== 'operator') return invalid(tokens[tokens.length - 1]);
  const unclosed = openParentheses.pop();
  return unclosed ? invalid(unclosed) : { expression };
}

export function searchLicensesByText(text: string, known: KnownLicenses, limit = 50): LicenseSearchResult[] {
  const query = text.trim().toLowerCase();
  if (!query) return [];

  const search = (licenses: LicenseSearchResult[]) => {
    const matches = (startsWithQuery: boolean) => licenses.filter(({ id, name }) => {
      const idStarts = id.toLowerCase().replace(scancodePrefix.toLowerCase(), '').startsWith(query);
      return idStarts === startsWithQuery && (idStarts || id.toLowerCase().includes(query) || name.toLowerCase().includes(query));
    });
    return [...matches(true), ...matches(false)];
  };
  const list = (names: Readonly<Record<string, string>>, prefix = '') => Object.entries(names).map(([id, name]) => ({ id: `${prefix}${id}`, name }));

  return [
    ...search(known.custom.map(({ license_ref, name }) => ({ id: license_ref, name }))),
    ...search(list(known.licenses)),
    ...search(list(known.scancode, scancodePrefix)),
  ].slice(0, limit);
}

export function searchLicenseExceptionsByText(text: string, { exceptions }: KnownLicenses): LicenseSearchResult[] {
  return searchLicensesByText(text, { licenses: exceptions, exceptions: {}, scancode: {}, custom: [] });
}
