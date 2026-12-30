/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Observable, firstValueFrom, of, throwError } from 'rxjs';
import type { PublishedSbom, ReleaseSummary } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { buildReleaseSummary } from '@shared/releases/release.testing';
import { buildPublishedSbomVersion } from '../sbom-page.testing';
import { publishBlockReason, publishOrCheckPublished } from './publish-release-sbom';

const published = { document_version: 2, published_at: '2026-12-12T10:00:00', open_questions: 0 };

describe('publishBlockReason', () => {
  it('is off while a file is being read again', () => {
    expect(publishBlockReason(buildReleaseSummary(), true, [])).toBe('Packages still load.');
  });

  it('names the lock files that are not read yet, also for a published release', () => {
    const reason = "The server hasn't read this lock file yet: a.lock. Packages can be missing until then.";
    expect(publishBlockReason(buildReleaseSummary(), false, ['a.lock'])).toBe(reason);
    expect(publishBlockReason(buildReleaseSummary({ published }), false, ['a.lock'])).toBe(reason);
    expect(publishBlockReason(buildReleaseSummary({ reading_newer_build: true }), false, ['a.lock'])).toBe('Loading a new build');
  });

  it.each<[string | null, Partial<ReleaseSummary>]>([
    [null, {}],
    [null, { published, changed_since_published: true }],
    ['Nothing changed since SBOM 2', { published }],
    ['Packages still load.', { state: { type: 'reading', done: 1, total: 3 } }],
    ['Packages still load.', { state: { type: 'waiting', no_worker: false } }],
    ['Loading a new build', { reading_newer_build: true }],
    ['Failed to read the packages', { state: { type: 'failed', failure: 'ReadingError', message: 'Out of memory' } }],
    ['Someone deleted the build for this release.', { state: { type: 'build_removed' } }],
  ])('%s', (reason, fields) => {
    expect(publishBlockReason(buildReleaseSummary(fields), false, [])).toBe(reason);
  });
});

describe('publishOrCheckPublished', () => {
  const third = buildPublishedSbomVersion({ document_version: 3 });
  const second = buildPublishedSbomVersion({ document_version: 2 });

  function publish(answer: Observable<PublishedSbom>, versions: Observable<PublishedSbom[]>) {
    const api = { publish: vi.fn(() => answer), listPublishedSbomVersions: vi.fn(() => versions) };
    return { api, result: firstValueFrom(publishOrCheckPublished(api, api, { id: 'r1', published }, { reason: null, commit: '3f9c1aa' })) };
  }

  it('returns the published version', async () => {
    const { api, result } = publish(of(third), of([]));
    expect(await result).toBe(third);
    expect(api.listPublishedSbomVersions).not.toHaveBeenCalled();
  });

  it('a lost reply counts as published when the server has a newer version', async () => {
    const { api, result } = publish(throwError(() => new ApiError('Bad gateway', 502)), of([third, second]));
    expect(await result).toBe(third);
    expect(api.publish).toHaveBeenCalledTimes(1);
  });

  it('a second try after a lost reply finds the version of the first one', async () => {
    const { result } = publish(throwError(() => new ApiError('Nothing changed', 409, 'nothing_changed')), of([third, second]));
    expect(await result).toBe(third);
  });

  it.each([
    ['without a newer version', of([second])],
    ['when the check fails too', throwError(() => new ApiError('Offline', 0))],
  ])('a lost reply asks to look at the published versions first %s', async (_name, versions) => {
    const { result } = publish(throwError(() => new ApiError('Offline', 0)), versions);
    await expect(result).rejects.toThrow('The server did not answer. Look at Published versions before you publish again.');
  });

  it('a refusal keeps the text of the server and does not check', async () => {
    const { api, result } = publish(throwError(() => new ApiError('Packages are not read yet', 409, 'release_still_reading')), of([third]));
    await expect(result).rejects.toThrow('Packages are not read yet');
    expect(api.listPublishedSbomVersions).not.toHaveBeenCalled();
  });
});
