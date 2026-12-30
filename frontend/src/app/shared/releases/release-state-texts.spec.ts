/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { ReleaseState, ReleaseSummary } from '@core/models';
import { builtFromLabel, builtFromText, countReleasesToFix, getReleaseStateDisplay, isReleaseToFix, newQuestionsSinceSbomText, publishedDayText, releaseStateNotes, releasesToFixText, unreadLockFilesText } from './release-state-texts';
import { buildReleaseSummary } from './release.testing';

const product = { next_release_branch: 'main', builds_next_release_branch: true };

function shown(state: ReleaseState, numbered: boolean, fields: Partial<ReleaseSummary> = {}, of = product) {
  const { label, phase, detail } = getReleaseStateDisplay(buildReleaseSummary({ state, version: numbered ? '2.4.0' : null, ...fields }), of);
  return [label, phase, ...(detail ? [detail.text, detail.actions] : [])];
}

describe('getReleaseStateDisplay', () => {
  it('waits for a worker or names the missing worker', () => {
    expect(shown({ type: 'waiting', no_worker: false }, true)).toEqual(['Queued', 'queued', 'Waiting for a worker', []]);
    expect(shown({ type: 'waiting', no_worker: true }, true))
      .toEqual(['Waiting', 'queued', 'No connected worker can read SBOM data. Update a worker.', []]);
  });

  it('waits for a build of the branch or offers the missing trigger', () => {
    expect(shown({ type: 'no_finished_build' }, false)).toEqual(['Waiting', 'queued', 'No finished build of main yet', []]);
    expect(shown({ type: 'no_finished_build' }, false, {}, { ...product, builds_next_release_branch: false }))
      .toEqual(['Not built', 'action-needed', 'No trigger builds main.', ['add-trigger']]);
  });

  it('counts the packages that were read', () => {
    expect(shown({ type: 'reading', done: 214, total: 230 }, true)).toEqual(['Reading', 'running', '214 of 230 packages', []]);
    expect(shown({ type: 'reading', done: 0, total: 0 }, true)).toEqual(['Reading', 'running']);
  });

  it('offers the way out of each failure', () => {
    const notBuilt = { type: 'failed', failure: 'NotBuilt', message: 'gateway was not built' } as const;
    const notReadable = { type: 'failed', failure: 'FilesNotReadable', message: 'This project cannot read the files of the build' } as const;
    const readingError = { type: 'failed', failure: 'ReadingError', message: 'Connection to the cache was lost' } as const;
    expect(shown(notBuilt, true)).toEqual(['Failed', 'failure', 'gateway was not built', ['open-evaluation', 'use-another-build']]);
    expect(shown(notBuilt, false)).toEqual(['Failed', 'failure', 'gateway was not built', ['open-evaluation', 'open-product-settings']]);
    expect(shown(notReadable, true)).toEqual(['Failed', 'failure', notReadable.message, ['use-another-build']]);
    expect(shown(notReadable, false)).toEqual(['Failed', 'failure', notReadable.message, []]);
    expect(shown(readingError, true)).toEqual(['Failed', 'failure', readingError.message, ['try-again']]);
    expect(shown({ type: 'build_removed' }, true)).toEqual(['Build deleted', 'failure', '', ['use-another-build']]);
    expect(shown({ type: 'build_removed' }, false)).toEqual(['Build deleted', 'failure', 'Updated with the next build of main', []]);
  });

  it('counts the open questions of a release that was read', () => {
    expect(shown({ type: 'ready', open_questions: 3, open_questions_can_change: false, all_packages_known: true }, true)).toEqual(['3 to fix', 'action-needed']);
    expect(shown({ type: 'ready', open_questions: 0, open_questions_can_change: false, all_packages_known: true }, true)).toEqual(['Complete', 'success']);
  });

  it('is incomplete without an open question if a package is unknown and all lock files are read, also after a reader timed out', () => {
    const state = { type: 'ready', open_questions: 0, open_questions_can_change: false, all_packages_known: false } as const;
    expect(shown(state, true)).toEqual(['Incomplete', 'action-needed']);
    expect(shown({ ...state, open_questions: 2 }, true)).toEqual(['2 to fix', 'action-needed']);
    expect(shown({ ...state, open_questions_can_change: true, has_unread_lock_files: false }, true)).toEqual(['Incomplete', 'action-needed']);
    expect(shown({ ...state, open_questions_can_change: true, has_unread_lock_files: true }, true)).toEqual(['0 to fix so far', 'queued']);
  });

  it('shows a count that can still change as not final, also without an open question', () => {
    expect(shown({ type: 'ready', open_questions: 3, open_questions_can_change: true, all_packages_known: true }, true)).toEqual(['3 to fix so far', 'action-needed']);
    expect(shown({ type: 'ready', open_questions: 0, open_questions_can_change: true, all_packages_known: true, has_unread_lock_files: true }, true)).toEqual(['0 to fix so far', 'queued']);
    expect(shown({ type: 'ready', open_questions: 0, open_questions_can_change: true, all_packages_known: true, has_unread_lock_files: false }, true)).toEqual(['Complete', 'success']);
  });
});

describe('unreadLockFilesText', () => {
  it('names the files and that packages can be missing', () => {
    expect(unreadLockFilesText([])).toBeNull();
    expect(unreadLockFilesText(['src/Cargo.lock'])).toBe("The server hasn't read this lock file yet: src/Cargo.lock. Packages can be missing until then.");
    expect(unreadLockFilesText(['a.lock', 'b.lock'])).toBe("The server hasn't read these lock files yet: a.lock and b.lock. Packages can be missing until then.");
    expect(unreadLockFilesText(['src!/linux-7.3/Cargo.lock'])).toContain(' yet: linux-7.3/Cargo.lock. ');
  });

  it('names at most 5 files', () => {
    const files = Array.from({ length: 7 }, (_, index) => `${index}.lock`);
    expect(unreadLockFilesText(files)).toContain('0.lock, 1.lock, 2.lock, 3.lock, 4.lock and 2 more.');
  });
});

describe('newQuestionsSinceSbomText', () => {
  const text = (openNow: number, openWhenPublished: number | null) =>
    newQuestionsSinceSbomText(buildReleaseSummary({
      state: { type: 'ready', open_questions: openNow, open_questions_can_change: false, all_packages_known: true },
      published: openWhenPublished === null ? null : { document_version: 2, published_at: '2026-12-12T10:00:00', open_questions: openWhenPublished },
    }));

  it('counts the questions after an SBOM without open questions', () => {
    expect(text(7, 0)).toBe('7 new questions since SBOM 2');
    expect(text(1, 0)).toBe('1 new question since SBOM 2');
  });

  it('only compares the numbers after an SBOM with open questions', () => {
    expect(text(7, 3)).toBe('7 open questions, SBOM 2 was published with 3');
  });

  it('has no text when no question was added, before the first SBOM and while the release is read', () => {
    expect(text(0, 0)).toBeNull();
    expect(text(3, 3)).toBeNull();
    expect(text(2, 3)).toBeNull();
    expect(text(7, null)).toBeNull();
    const published = { document_version: 1, published_at: '2026-12-12T10:00:00', open_questions: 0 };
    expect(newQuestionsSinceSbomText(buildReleaseSummary({ state: { type: 'reading', done: 1, total: 2 }, published }))).toBeNull();
  });

  it('has no text while the number of open questions can change', () => {
    const state: ReleaseState = { type: 'ready', open_questions: 1, open_questions_can_change: true, all_packages_known: true };
    const published = { document_version: 1, published_at: '2026-12-12T10:00:00', open_questions: 0 };
    expect(newQuestionsSinceSbomText(buildReleaseSummary({ state, published }))).toBeNull();
  });
});

describe('releaseStateNotes', () => {
  const notes = (fields: Partial<ReleaseSummary>) =>
    releaseStateNotes(buildReleaseSummary(fields)).map(({ text, actions }) => [text, actions]);

  it('has none for a release without news', () => {
    expect(notes({})).toEqual([]);
  });

  it('names a newer build that cannot replace the shown one', () => {
    const commit = '3f9c1aa';
    expect(notes({ version: null, reading_newer_build: true })).toEqual([['Reading a newer build', []]]);
    expect(notes({ version: null, failed_newest_commit: { commit, failure: 'NotBuilt', message: 'gateway was not built' } }))
      .toEqual([['gateway was not built in 3f9c1aa', ['open-product-settings']]]);
    expect(notes({ version: null, failed_newest_commit: { commit, failure: 'ReadingError', message: 'Connection to the cache was lost' } }))
      .toEqual([['3f9c1aa could not be read: Connection to the cache was lost', ['try-again']]]);
  });

  it('names a tag that was built again and a release that customers do not see', () => {
    expect(notes({ uses_older_tag_build: true })).toEqual([['The tag was built again', ['use-another-build']]]);
    expect(notes({ unlisted_reason: 'Wrong key' })).toEqual([['Hidden from customer page: Wrong key', []]]);
  });
});

describe('releasesToFixText', () => {
  it('counts the releases that need work and leaves out the ones that wait', () => {
    const states: ReleaseState[] = [
      { type: 'ready', open_questions: 3, open_questions_can_change: false, all_packages_known: true },
      { type: 'ready', open_questions: 0, open_questions_can_change: false, all_packages_known: true },
      { type: 'build_removed' },
      { type: 'waiting', no_worker: true },
      { type: 'failed', failure: 'ReadingError', message: 'Connection to the cache was lost' },
    ];
    const text = (count: number) => releasesToFixText(states.slice(0, count).map((state) => buildReleaseSummary({ state })), product);
    expect(text(5)).toBe('3 releases to fix');
    expect(text(2)).toBe('1 release to fix');
    expect(releasesToFixText([buildReleaseSummary({ state: states[1] })], product)).toBeNull();
  });

  const incomplete = { type: 'ready', open_questions: 0, open_questions_can_change: false, all_packages_known: false } as const;
  const published = { document_version: 1, published_at: '2026-12-12T10:00:00', open_questions: 0 };

  it('leaves out a published release that is only incomplete until its SBOM changes', () => {
    const toFix = (fields: Partial<ReleaseSummary>) => isReleaseToFix(buildReleaseSummary({ state: incomplete, ...fields }), product);
    expect(toFix({})).toBe(true);
    expect(toFix({ published })).toBe(false);
    expect(toFix({ published, changed_since_published: true })).toBe(true);
    expect(toFix({ published, state: { ...incomplete, open_questions: 1 } })).toBe(true);
  });

  it('counts the next and the newest release, and older ones only while they are not published', () => {
    const state = { ...incomplete, open_questions: 1 };
    const releases = [
      buildReleaseSummary({ version: null, state }),
      buildReleaseSummary({ version: '3', state, published }),
      buildReleaseSummary({ version: '2', state, published }),
      buildReleaseSummary({ version: '1', state }),
    ];
    expect(countReleasesToFix(releases, product)).toBe(3);
    expect(countReleasesToFix(releases.slice(2), product)).toBe(2);
  });
});

describe('builtFromText', () => {
  it('names a tag alone, a branch with its commit and a commit without both', () => {
    expect(builtFromText('v2.4.0', '3f9c1aa')).toBe('v2.4.0');
    expect(builtFromText('main', '3f9c1aa')).toBe('main, 3f9c1aa');
    expect(builtFromText(null, '3f9c1aa')).toBe('commit 3f9c1aa');
    expect(builtFromText(null, null)).toBeNull();
  });

  it('adds the time to an evaluation', () => {
    const now = new Date(2026, 11, 26, 18, 0).getTime();
    const at = (day: number) => new Date(2026, 11, day, 14, 2).toISOString();
    expect(builtFromLabel({ git_ref: 'main', commit: '3f9c1aa', created_at: at(26) }, now)).toBe('main, 3f9c1aa, today 14:02');
    expect(builtFromLabel({ git_ref: null, commit: '3f9c1aa', created_at: at(24) }, now)).toBe('commit 3f9c1aa, Dec 24 14:02');
  });
});

describe('publishedDayText', () => {
  it('names the day and the number, with the year when it is another one', () => {
    const now = new Date(2026, 11, 26).getTime();
    const published = { document_version: 2, published_at: '2026-12-12T10:00:00', open_questions: 0 };
    expect(publishedDayText(published, now)).toBe('Dec 12');
    expect(publishedDayText({ ...published, published_at: '2025-11-02T10:00:00' }, now)).toBe('Nov 2, 2025');
  });
});
