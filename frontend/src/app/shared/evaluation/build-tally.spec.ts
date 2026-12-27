/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { BuildStatusCounts } from '@core/models';
import { buildTally, buildingCountText, getBuildCountTextPieces } from './build-tally';

const counts = (c: Partial<BuildStatusCounts>): BuildStatusCounts => ({
  completed: 0, failed: 0, building: 0, queued: 0, substituted: 0, aborted: 0, dependency_failed: 0, ...c,
});

describe('buildTally', () => {
  it('counts every build to build against one total and leaves substituted builds to the overall count', () => {
    expect(buildTally(counts({ completed: 500, failed: 34, building: 6, queued: 1110, substituted: 5400, aborted: 100, dependency_failed: 7 }), 'Building'))
      .toEqual(expect.objectContaining({ built: 500, total: 1757, overall: 7157, failed: 34, blocked: 7, aborted: 100 }));
  });

  it('falls back to the substituted builds when nothing had to be built, matching the full bar', () => {
    expect(buildTally(counts({ substituted: 20 }), 'Completed')).toEqual(expect.objectContaining({ built: 20, total: 20, overall: 20, failed: 0, blocked: 0, aborted: 0 }));
  });

  it('counts the unfinished builds of a finished evaluation as aborted, without building stripes', () => {
    const tally = buildTally(counts({ completed: 1, building: 1, queued: 2 }), 'Aborted');
    expect(tally.aborted).toBe(3);
    expect(tally.counts).toEqual(counts({ completed: 1, aborted: 3 }));
  });

  it('carries the building builds and the dependencies among them, never more dependencies than builds', () => {
    expect(buildTally(counts({ completed: 1, building: 27, queued: 2 }), 'Building', 26)).toEqual(expect.objectContaining({ building: 27, buildingDependencies: 26 }));
    expect(buildTally(counts({ completed: 1, building: 3 }), 'Building', 9)).toEqual(expect.objectContaining({ building: 3, buildingDependencies: 3 }));
    expect(buildTally(counts({ completed: 1, building: 3 }), 'Aborted', 3)).toEqual(expect.objectContaining({ building: 0, buildingDependencies: 0 }));
  });
});

describe('buildingCountText', () => {
  it('names the dependencies among the building builds, singular and plural, and nothing when all are packages', () => {
    expect(buildingCountText(27, 26)).toBe('27 building (26 dependencies)');
    expect(buildingCountText(2, 1)).toBe('2 building (1 dependency)');
    expect(buildingCountText(2)).toBe('2 building');
  });
});

describe('getBuildCountTextPieces', () => {
  it('never counts a failed or blocked build as built and leaves out empty parts', () => {
    const pieces = getBuildCountTextPieces(buildTally(counts({ completed: 1, failed: 1, dependency_failed: 1 }), 'Failed'));
    expect(pieces.map((piece) => piece.text)).toEqual(['1 of 3 built', '1 failed', '1 blocked']);
  });

  it('marks the total as a lower bound while the evaluation still finds builds', () => {
    const text = (status: 'EvaluatingDerivation' | 'Building') => getBuildCountTextPieces(buildTally(counts({ completed: 1, queued: 281 }), status))[0].text;
    expect(text('EvaluatingDerivation')).toBe('1 of at least 282 built');
    expect(text('Building')).toBe('1 of 282 built');
  });

  it('names the building builds after the built count while the evaluation runs, and not once it finished', () => {
    const running = getBuildCountTextPieces(buildTally(counts({ completed: 547, building: 27, queued: 2000, failed: 39 }), 'Building', 26));
    expect(running.map((piece) => [piece.tone, piece.text])).toEqual([['built', '547 of 2613 built'], ['building', '27 building (26 dependencies)'], ['failed', '39 failed']]);
    const finished = getBuildCountTextPieces(buildTally(counts({ completed: 1, building: 1 }), 'Aborted', 1));
    expect(finished.map((piece) => piece.text)).toEqual(['1 of 2 built', '1 aborted']);
  });

  it('names the unit when one is given', () => {
    expect(getBuildCountTextPieces({ built: 1, total: 1, failed: 0, blocked: 0, aborted: 0 }, 'package')[0].text).toBe('1 of 1 package built');
  });
});
