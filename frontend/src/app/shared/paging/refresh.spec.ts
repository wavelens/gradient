/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { NEVER, Subject, of, throwError } from 'rxjs';
import { ApiError } from '@core/services/api.service';
import { pollWhileTabVisible, reloadOneAtATime, runReloadIntervalWhileTabVisible } from './refresh';

describe('reloadOneAtATime', () => {
  it('finishes the active request and starts one more for all triggers during it', () => {
    const triggers = new Subject<void>();
    const answers = [new Subject<number>(), new Subject<number>()];
    const request = vi.fn(() => answers[request.mock.calls.length - 1] ?? NEVER);
    const received: number[] = [];
    triggers.pipe(reloadOneAtATime(request)).subscribe((value) => received.push(value));
    triggers.next();
    triggers.next();
    triggers.next();
    expect(request).toHaveBeenCalledTimes(1);

    answers[0].next(1);
    answers[0].complete();
    expect(request).toHaveBeenCalledTimes(2);
    answers[1].next(2);
    answers[1].complete();
    expect(request).toHaveBeenCalledTimes(2);
    expect(received).toEqual([1, 2]);
  });

  it('keeps reacting to triggers after a failed request', () => {
    const triggers = new Subject<void>();
    const request = vi.fn().mockReturnValueOnce(throwError(() => new Error('down'))).mockReturnValue(of(1));
    const received: number[] = [];
    triggers.pipe(reloadOneAtATime<number>(request)).subscribe((value) => received.push(value));
    triggers.next();
    triggers.next();
    expect(received).toEqual([1]);
  });
});

describe('runReloadIntervalWhileTabVisible', () => {
  let visibility: DocumentVisibilityState;

  beforeEach(() => {
    vi.useFakeTimers();
    visibility = 'visible';
    vi.spyOn(document, 'visibilityState', 'get').mockImplementation(() => visibility);
  });

  afterEach(() => {
    TestBed.resetTestingModule();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('reloads on every tick while the tab is visible and keeps going after a failure', () => {
    const fetch = vi.fn().mockReturnValueOnce(throwError(() => new Error('down'))).mockReturnValue(of(1));
    TestBed.runInInjectionContext(() => runReloadIntervalWhileTabVisible(fetch, 1000));
    vi.advanceTimersByTime(3000);
    expect(fetch).toHaveBeenCalledTimes(3);
  });

  it('reloads on the next tick after a late one', () => {
    const fetch = vi.fn(() => of(1));
    TestBed.runInInjectionContext(() => runReloadIntervalWhileTabVisible(fetch, 1000));
    vi.setSystemTime(Date.now() + 50);
    vi.advanceTimersByTime(1000);
    vi.setSystemTime(Date.now() - 50);
    vi.advanceTimersByTime(1000);
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it('skips ticks in a hidden tab and catches up when the tab shows again', () => {
    const fetch = vi.fn(() => of(1));
    TestBed.runInInjectionContext(() => runReloadIntervalWhileTabVisible(fetch, 1000));
    visibility = 'hidden';
    vi.advanceTimersByTime(3000);
    expect(fetch).not.toHaveBeenCalled();

    visibility = 'visible';
    document.dispatchEvent(new Event('visibilitychange'));
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it('does not reload on every return to the tab', () => {
    const fetch = vi.fn(() => of(1));
    TestBed.runInInjectionContext(() => runReloadIntervalWhileTabVisible(fetch, 10_000));
    vi.advanceTimersByTime(10_000);
    document.dispatchEvent(new Event('visibilitychange'));
    vi.advanceTimersByTime(5000);
    document.dispatchEvent(new Event('visibilitychange'));
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it('waits for a slow answer and gives up a request without one', () => {
    const slow = new Subject<number>();
    const fetch = vi.fn().mockReturnValueOnce(slow).mockReturnValue(NEVER);
    TestBed.runInInjectionContext(() => runReloadIntervalWhileTabVisible(fetch, 1000));
    vi.advanceTimersByTime(5000);
    expect(slow.observed).toBe(true);
    expect(fetch).toHaveBeenCalledTimes(1);

    slow.complete();
    vi.advanceTimersByTime(1000);
    expect(fetch).toHaveBeenCalledTimes(2);

    vi.advanceTimersByTime(61_000);
    expect(fetch).toHaveBeenCalledTimes(3);
  });
});

describe('pollWhileTabVisible', () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it('keeps the answer of a request that takes longer than the interval', () => {
    const answers: number[] = [];
    const slow = new Subject<number>();
    const request = vi.fn(() => slow);
    const poll = pollWhileTabVisible(document, 1000, request).subscribe((answer) => answers.push(answer));
    vi.advanceTimersByTime(5000);
    slow.next(1);
    expect(request).toHaveBeenCalledTimes(1);
    expect(answers).toEqual([1]);
    poll.unsubscribe();
  });

  it('asks again after a server error and stops at a refusal', () => {
    for (const status of [0, 429, 500, 502]) {
      const request = vi.fn(() => throwError(() => new ApiError('down', status)));
      const failures: unknown[] = [];
      const poll = pollWhileTabVisible(document, 1000, request, (error) => failures.push(error)).subscribe();
      vi.advanceTimersByTime(2000);
      expect(request).toHaveBeenCalledTimes(3);
      expect(failures).toHaveLength(3);
      poll.unsubscribe();
    }
    for (const status of [401, 403, 404, 410]) {
      const request = vi.fn(() => throwError(() => new ApiError('refused', status)));
      const stopped = vi.fn();
      pollWhileTabVisible(document, 1000, request).subscribe({ error: stopped });
      vi.advanceTimersByTime(5000);
      expect(request).toHaveBeenCalledTimes(1);
      expect(stopped).toHaveBeenCalledOnce();
    }
  });
});
