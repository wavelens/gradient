/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { isEmailOrWebAddress } from '@shared/forms/validators';

export interface AuthorNameAndAddress {
  name: string;
  address: string;
}

export function splitAuthorText(author: string): AuthorNameAndAddress {
  const [, quotedName, plainName, address] = /(?:^|,)\s*(?:"([^"]*)"|([^<>,"]*))\s*<([^<>]*)>/.exec(author) ?? [];
  if (address !== undefined) return { name: (quotedName ?? plainName).trim(), address: address.trim() };
  const text = author.trim();
  return isEmailOrWebAddress(text) ? { name: '', address: text } : { name: text, address: '' };
}

export function joinAuthorNameAndAddress({ name, address }: AuthorNameAndAddress): string | null {
  const cleanName = name.replace(/[<>"]/g, '').trim();
  const cleanAddress = address.trim();
  if (!cleanAddress) return cleanName || null;
  if (!cleanName) return cleanAddress;
  return `${cleanName.includes(',') ? `"${cleanName}"` : cleanName} <${cleanAddress}>`;
}
