/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { firstValueFrom } from 'rxjs';
import { ApiError, ApiService, apiErrorMessage } from './api.service';
import { apiPath } from './api-path';

describe('ApiService errors', () => {
  function setup() {
    TestBed.configureTestingModule({ providers: [provideHttpClient(), provideHttpClientTesting()] });
    return { api: TestBed.inject(ApiService), http: TestBed.inject(HttpTestingController) };
  }

  async function failure(promise: Promise<unknown>): Promise<ApiError> {
    try {
      await promise;
    } catch (error) {
      return error as ApiError;
    }
    throw new Error('the request did not fail');
  }

  it('passes on the sentence from the server', async () => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.delete(apiPath`projects/acme`)));
    http.expectOne(() => true).flush({ error: true, message: 'Project has running evaluations' }, { status: 409, statusText: 'Conflict' });
    const error = await result;
    expect(error).toBeInstanceOf(ApiError);
    expect(error.message).toBe('Project has running evaluations');
    expect(error.status).toBe(409);
  });

  it('names the release that already has the version', async () => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.post(apiPath`tasks/acme/web/releases`, {})));
    http.expectOne(() => true).flush(
      { error: true, message: 'This product already has the version 2.4.0', existing_release: 'r1' },
      { status: 409, statusText: 'Conflict' },
    );
    expect((await result).existingReleaseId).toBe('r1');
  });

  it('carries the number of published SBOMs that block a deletion', async () => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.delete(apiPath`tasks/acme/web`)));
    http.expectOne(() => true).flush({ error: true, message: 'This task has published SBOMs', published_sboms: 2 }, { status: 409, statusText: 'Conflict' });
    expect((await result).publishedSbomCount).toBe(2);
  });

  it('carries the permissions that a refused request lacks', async () => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.delete(apiPath`tasks/acme/web`)));
    http.expectOne(() => true).flush({ error: true, message: 'No access', missing_permissions: ['editProducts'] }, { status: 403, statusText: 'Forbidden' });
    expect((await result).missingPermissions).toEqual(['editProducts']);
  });

  it('asks to sign in on a 401 instead of the server text', async () => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.put(apiPath`projects/acme`, {})));
    http.expectOne(() => true).flush({ error: true, code: 'unauthorized', message: 'Unable to decode token' }, { status: 401, statusText: 'Unauthorized' });
    expect((await result).message).toBe('Sign in to continue.');
  });

  it('keeps the server text for a refused sign-in', async () => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.post(apiPath`auth/basic/login`, {})));
    http.expectOne(() => true).flush({ error: true, code: 'invalid_credentials', message: 'Invalid credentials' }, { status: 401, statusText: 'Unauthorized' });
    expect((await result).message).toBe('Invalid credentials');
  });

  it('never shows the transport text when the server gave no reason', async () => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.post(apiPath`evals/e1/retry`)));
    http.expectOne(() => true).flush('', { status: 500, statusText: 'Internal Server Error' });
    const error = await result;
    expect(error.message).not.toContain('Http failure');
    expect(error.message).toBe('The server failed to process the request. Try again later.');
  });

  it('names the wait from Retry-After on a rate-limited request', async () => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.post(apiPath`auth/basic/login`, {})));
    http.expectOne(() => true).flush('Too Many Requests! Wait for 6s', { status: 429, statusText: 'Too Many Requests', headers: { 'retry-after': '6' } });
    const error = await result;
    expect(error.retryAfterSeconds).toBe(6);
    expect(error.message).toBe('Too many requests. Try again in 6 seconds.');
  });

  it.each([
    ['The server is already checking another program. Try again after the time in the Retry-After header.', 'The server is already checking another program. Try again in 10 seconds.'],
    ['The upstream cache is slow. See the Retry-After field.', 'The upstream cache is slow. Try again in 10 seconds.'],
    ['The server is busy', 'The server is busy. Try again in 10 seconds.'],
    [undefined, 'The server is not available. Try again in 10 seconds.'],
    ['The server is busy with password checks. Wait for the duration in the Retry-After header. Then try again.', 'The server is busy with password checks. Try again in 10 seconds.'],
  ])('names the seconds instead of the header of the answer: %s', async (message, shown) => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.post(apiPath`projects/acme/lock-file-parsers`, {})));
    http.expectOne(() => true).flush({ error: true, code: 'service_unavailable', message }, { status: 503, statusText: 'Service Unavailable', headers: { 'retry-after': '10' } });
    expect((await result).message).toBe(shown);
  });

  it('keeps the text of a 503 without a waiting time', async () => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.post(apiPath`projects/acme/lock-file-parsers`, {})));
    http.expectOne(() => true).flush({ error: true, code: 'service_unavailable', message: "The server couldn't start the compiler" }, { status: 503, statusText: 'Service Unavailable' });
    expect((await result).message).toBe("The server couldn't start the compiler");
  });

  it('fails a request whose answer has no body, so the page shows an error instead of crashing', async () => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.get(apiPath`projects`)));
    http.expectOne(() => true).flush(null, { status: 200, statusText: 'OK' });
    const error = await result;
    expect(error).toBeInstanceOf(ApiError);
    expect(error.message).toBe('The server returned an empty response. Try again later.');
  });

  it('accepts a No Content answer without a body', async () => {
    const { api, http } = setup();
    const result = firstValueFrom(api.delete(apiPath`caches/c/nars/h`));
    http.expectOne(() => true).flush(null, { status: 204, statusText: 'No Content' });
    expect(await result).toBeUndefined();
  });

  it('reads the reason of a failed download from its JSON body', async () => {
    const { api, http } = setup();
    const result = failure(firstValueFrom(api.getBlob(apiPath`evals/e1/report`)));
    const body = new Blob([JSON.stringify({ error: true, message: 'Missing permission viewWorkers' })]);
    http.expectOne(() => true).flush(body, { status: 403, statusText: 'Forbidden' });
    const error = await result;
    expect(error).toBeInstanceOf(ApiError);
    expect(error.message).toBe('Missing permission viewWorkers');
  });

  it('falls back to the caller text for errors that did not come from the server', () => {
    expect(apiErrorMessage(new ApiError('Name taken', 409), 'Failed to save.')).toBe('Name taken');
    expect(apiErrorMessage(new TypeError('x is undefined'), 'Failed to save.')).toBe('Failed to save.');
  });
});
