/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

const bytesPerPart = 0x8000;

export async function readFileAsBase64(file: File): Promise<string> {
  const bytes = new Uint8Array(await file.arrayBuffer());
  const parts: string[] = [];
  for (let start = 0; start < bytes.length; start += bytesPerPart) parts.push(String.fromCharCode(...bytes.subarray(start, start + bytesPerPart)));
  return btoa(parts.join(''));
}
