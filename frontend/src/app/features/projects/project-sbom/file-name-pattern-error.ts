/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

const maxPatternLength = 255;

export function getFileNamePatternError(typedPattern: string): string | null {
  const pattern = typedPattern.trim();
  if (!pattern) return null;
  const isAllowed = pattern.length <= maxPatternLength && !/[/\\\p{Cc}]/u.test(pattern) && !/^(?:\*+|\.{1,2})$/.test(pattern) && !/^built-in:/i.test(pattern);
  return isAllowed ? null : 'Enter a file name without folders, such as custom.lock or *.lock';
}
