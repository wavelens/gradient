/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { formatBytes, formatCount, formatDuration, formatMebibytes, formatPercent, formatQuantity } from './units';

describe('formatBytes', () => {
  it('picks the largest binary unit that keeps the number readable', () => {
    expect(formatBytes(0)).toBe('0 B');
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(1536)).toBe('1.5 KiB');
    expect(formatBytes(5 * 1024 ** 3)).toBe('5.0 GiB');
    expect(formatBytes(3.2 * 1024 ** 4)).toBe('3.2 TiB');
  });

  it('drops the decimal once three digits carry the precision', () => {
    expect(formatBytes(734 * 1024 ** 2)).toBe('734 MiB');
  });

  it('shows a dash for a missing value', () => {
    expect(formatBytes(null)).toBe('-');
    expect(formatBytes(undefined)).toBe('-');
  });
});

describe('formatMebibytes', () => {
  it('reads a worker RAM figure in the unit that fits', () => {
    expect(formatMebibytes(64_000)).toBe('62.5 GiB');
    expect(formatMebibytes(512)).toBe('512 MiB');
  });
});

describe('formatDuration', () => {
  it('scales from milliseconds up to days', () => {
    expect(formatDuration(850)).toBe('850 ms');
    expect(formatDuration(3_400)).toBe('3 s');
    expect(formatDuration(12_640)).toBe('13 s');
    expect(formatDuration(59_600)).toBe('1m 00s');
    expect(formatDuration(245_000)).toBe('4m 05s');
    expect(formatDuration(3_720_000)).toBe('1h 02m');
    expect(formatDuration(2 * 86_400_000 + 3_600_000)).toBe('2d 1h');
  });

  it('keeps one decimal under 10 ms so sub-millisecond axis ticks stay distinct', () => {
    expect(formatDuration(0)).toBe('0 ms');
    expect(formatDuration(0.24)).toBe('0.2 ms');
    expect(formatDuration(1.5)).toBe('1.5 ms');
    expect(formatDuration(12.4)).toBe('12 ms');
  });

  it('shows a dash for a missing value', () => {
    expect(formatDuration(null)).toBe('-');
  });
});

describe('formatCount', () => {
  it('abbreviates large counts', () => {
    expect(formatCount(999)).toBe('999');
    expect(formatCount(12_345)).toBe('12.3k');
    expect(formatCount(4_560_000)).toBe('4.56M');
  });
});

describe('formatPercent', () => {
  it('rounds a ratio to a readable share', () => {
    expect(formatPercent(0.1234)).toBe('12.3 %');
    expect(formatPercent(null)).toBe('-');
  });
});

describe('formatQuantity', () => {
  it('routes each reported unit to its formatter', () => {
    expect(formatQuantity(2 * 1024 ** 3, 'bytes')).toBe('2.0 GiB');
    expect(formatQuantity(2048, 'MB')).toBe('2.0 GiB');
    expect(formatQuantity(2048, 'MiB')).toBe('2.0 GiB');
    expect(formatQuantity(90_000, 'ms')).toBe('1m 30s');
    expect(formatQuantity(12_300, 'count')).toBe('12.3k');
  });

  it('keeps an unknown unit as a suffix', () => {
    expect(formatQuantity(93.25, 'Mbps')).toBe('93.3 Mbps');
    expect(formatQuantity(null, 'Mbps')).toBe('-');
  });
});
