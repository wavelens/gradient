/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

const BARE_SPECIAL = "A quoted pattern part can't be only !, * or **. A ! can only start a pattern.";

/// Mirrors `Wildcard::from_str` in `backend/gradient-types/src/wildcard.rs`.
export function wildcardError(wildcard: string, selectsAttributes = false): string | null {
  if (wildcard === '') return 'Enter a wildcard.';
  if (wildcard.trim() !== wildcard) return 'Remove the spaces around the wildcard.';
  if (wildcard.includes(',,')) return 'Remove the empty pattern between two commas.';
  for (const part of wildcard.split(',').map((p) => p.trim())) {
    const error = patternError(part, selectsAttributes);
    if (error) return error;
  }
  return null;
}

export function patternError(part: string, selectsAttributes = false): string | null {
  if (part === '') return 'Remove the empty pattern between two commas.';
  if (/\s/.test(part)) return 'Remove the spaces inside the pattern.';
  const exclusion = part.startsWith('!');
  const body = exclusion ? part.slice(1) : part;
  if (body === '') return BARE_SPECIAL;
  if (body.startsWith('.')) return "A pattern can't start with a period.";
  const segments = splitSegments(body);
  if (exclusion && segments.some((s) => !s.quoted && s.text.includes('*'))) {
    return selectsAttributes ? "Exclude patterns can't contain * or **." : "Skip patterns can't contain * or **.";
  }
  for (const { text, quoted } of segments) {
    if (quoted ? ['*', '**', '#', '!'].includes(text.replace(/^"+|"+$/g, '')) : text.startsWith('!')) return BARE_SPECIAL;
    if (!quoted && text.includes('#')) return "Wildcards can't use #. Use * for one level or ** for nested outputs.";
  }
  return null;
}

export function splitSegments(pattern: string): { text: string; quoted: boolean }[] {
  const segments: { text: string; quoted: boolean }[] = [];
  let text = '';
  let inQuotes = false;
  let quoted = false;
  for (const ch of pattern) {
    if (ch === '"') {
      inQuotes = !inQuotes;
      if (inQuotes) quoted = true;
      text += ch;
    } else if (ch === '.' && !inQuotes) {
      segments.push({ text, quoted });
      text = '';
      quoted = false;
    } else {
      text += ch;
    }
  }
  segments.push({ text, quoted });
  return segments;
}
