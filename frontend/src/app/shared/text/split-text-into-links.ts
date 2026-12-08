/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

export interface NoticeTextPart {
  text: string;
  href?: string;
}

const webAddressPattern = /https?:\/\/[^\s<>"']+/g;
const trailingPunctuationPattern = /[.,;:!?\]}*_~]+$/;

const count = (text: string, character: string) => text.split(character).length - 1;

function trimWebAddress(address: string): string {
  let trimmed = address.replace(trailingPunctuationPattern, '');
  while (trimmed.endsWith(')') && count(trimmed, ')') > count(trimmed, '(')) {
    trimmed = trimmed.slice(0, -1).replace(trailingPunctuationPattern, '');
  }
  return trimmed;
}

export function splitTextIntoLinks(text: string): NoticeTextPart[] {
  const parts: NoticeTextPart[] = [];
  let plainStart = 0;
  for (const match of text.matchAll(webAddressPattern)) {
    const address = trimWebAddress(match[0]);
    if (!URL.canParse(address)) continue;
    if (match.index > plainStart) parts.push({ text: text.slice(plainStart, match.index) });
    parts.push({ text: address, href: address });
    plainStart = match.index + address.length;
  }
  if (plainStart < text.length) parts.push({ text: text.slice(plainStart) });
  return parts;
}
