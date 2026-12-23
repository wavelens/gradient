/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

const PHASE_MARKER = /^::gradient-phase:: (.+?)\r?$/;

export function phaseMarker(line: string): string | null {
  return PHASE_MARKER.exec(line)?.[1] ?? null;
}

export function findPhaseMarkers(lines: readonly string[], firstLine: number): { name: string; line: number }[] {
  return lines.flatMap((line, i) => {
    const name = phaseMarker(line);
    return name === null ? [] : [{ name, line: firstLine + i }];
  });
}
