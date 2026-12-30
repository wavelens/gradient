/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

const versionCharacters = /^[A-Za-z0-9._+~-]{1,128}$/;

export const invalidReleaseVersionText = 'Use letters, digits and . _ + ~ - (at most 128 characters).';

export function isValidReleaseVersion(version: string): boolean {
  return versionCharacters.test(version);
}

function patternMatches(pattern: string, ref: string): boolean {
  const parts = pattern.split(/\*+/).map((part) => part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
  return new RegExp(`^${parts.join('.*')}$`).test(ref);
}

// The API can return the short name of a branch or tag without indicating which one it is, so only results that start with a digit count as a version.
export function suggestVersionFromRef(ref: string | null | undefined, tagPatterns: readonly string[]): string | null {
  if (!ref) return null;
  const pattern = tagPatterns.find((candidate) => !candidate.startsWith('!') && patternMatches(candidate, ref));
  const prefix = pattern?.includes('*') ? pattern.split('*', 1)[0] : '';
  const version = ref.slice(prefix.length).replace(/^v(?=\d)/, '').replace(/[^A-Za-z0-9._+~-]/g, '-');
  return /^\d/.test(version) ? version : null;
}
