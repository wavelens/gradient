/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

function toDisplayPath(storedPath: string): string {
  return storedPath.replace(/!\/\.(dep-v0|go\.buildinfo)$/, '').replaceAll('!/', '/');
}

function toArchivePath(storedPath: string): string {
  return toDisplayPath(storedPath.replace(/^[^/!]+!\/(?!\.(dep-v0|go\.buildinfo)$)/, ''));
}

export function toDisplayFilePath(storedPath: string, otherPaths: readonly string[] = [], preferredPath = toArchivePath): string {
  const isUnique = (shorten: (path: string) => string) => otherPaths.every((other) => other === storedPath || shorten(other) !== shorten(storedPath));
  return [preferredPath, toArchivePath, toDisplayPath].find(isUnique)?.(storedPath) ?? storedPath;
}

export function toDisplayFilePaths(storedPaths: readonly string[]): string[] {
  const sameArchivePaths = new Map<string, string[]>();
  for (const path of storedPaths) sameArchivePaths.set(toArchivePath(path), [...(sameArchivePaths.get(toArchivePath(path)) ?? []), path]);
  return storedPaths.map((path) => toDisplayFilePath(path, sameArchivePaths.get(toArchivePath(path))));
}
