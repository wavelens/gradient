/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

export interface VisibleRowRange {
  start: number;
  end: number;
}

const rowHeightInRem = 3.5;
const defaultFontSizeInPixels = 16;
const extraRows = 12;
const maxRowsShownInFull = 100;

export function getRowHeight(): number {
  return rowHeightInRem * (parseFloat(getComputedStyle(document.documentElement).fontSize) || defaultFontSizeInPixels);
}

export function getVisibleRowRange(top: number, bottom: number, rows: number, rowHeight: number): VisibleRowRange {
  if (rows <= maxRowsShownInFull) return { start: 0, end: rows };
  const start = Math.min(Math.max(0, Math.floor(top / rowHeight) - extraRows), Math.max(0, rows - 1));
  return { start, end: Math.min(rows, Math.max(start + 1, Math.ceil(bottom / rowHeight) + extraRows)) };
}

export function visibleRowCount(rows: number, rowsBeforeShowAll: number): number {
  return rows > rowsBeforeShowAll * 1.5 ? rowsBeforeShowAll : rows;
}
