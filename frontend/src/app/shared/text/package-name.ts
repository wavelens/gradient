/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

export function packageNameFromDerivationPath(path: string): string {
  const fileName = path.split('/').pop() ?? path;
  return fileName.replace(/^[^-]+-/, '').replace(/\.drv$/, '');
}

export function shortenHexRuns(name: string): string {
  return name.replace(/[0-9a-f]{12,}/g, (run) => run.slice(0, 7));
}
