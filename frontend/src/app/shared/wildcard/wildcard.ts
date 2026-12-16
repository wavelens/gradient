/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

export interface WildcardPattern {
  path: string;
  excluded: boolean;
}

export function parseWildcardPatterns(wildcard: string): WildcardPattern[] {
  return wildcard
    .split(',')
    .map((pattern) => pattern.trim())
    .filter(Boolean)
    .map((pattern) => (pattern.startsWith('!') ? { path: pattern.slice(1), excluded: true } : { path: pattern, excluded: false }));
}

export function patternsToWildcard(patterns: WildcardPattern[]): string {
  return patterns
    .map(({ path, excluded }) => ({ path: path.trim(), excluded }))
    .filter(({ path }) => path !== '')
    .map(({ path, excluded }) => (excluded ? `!${path}` : path))
    .join(',');
}
