/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { DOCUMENT, DestroyRef, inject } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import {
  EMPTY, Observable, OperatorFunction, catchError, defer, exhaustMap, filter, fromEvent, interval, merge, of, repeat, tap, throwError, timeout,
} from 'rxjs';
import { ApiError, isNonRetryableApiError } from '@core/services/api.service';

const requestTimeoutMs = 60_000;

function whileTabVisible(document: Document, ticks: Observable<unknown>): Observable<unknown> {
  return merge(ticks, fromEvent(document, 'visibilitychange')).pipe(filter(() => document.visibilityState === 'visible'));
}

export function giveUpAfterTimeout<T>(request: Observable<T>): Observable<T> {
  return request.pipe(timeout({
    each: requestTimeoutMs,
    with: () => throwError(() => new ApiError("The server didn't respond in time. The next attempt happens automatically.", 504)),
  }));
}

/// Failed requests and requests with no response repeat on the next tick. Refusals end polling with that error, because the same request can only return the same response.
export function pollWhileTabVisible<T>(
  document: Document,
  millisecondsBetweenTicks: number,
  request: () => Observable<T>,
  onFailure: (error: unknown) => void = () => undefined,
): Observable<T> {
  return whileTabVisible(document, merge(of(0), interval(millisecondsBetweenTicks))).pipe(
    exhaustMap(() => giveUpAfterTimeout(request()).pipe(
      catchError((error: unknown) => {
        if (isNonRetryableApiError(error)) return throwError(() => error);
        onFailure(error);
        return EMPTY;
      }),
    )),
  );
}

/// Never run two requests at the same time. Triggers that arrive during a request start exactly one more request after it.
export function reloadOneAtATime<T>(request: () => Observable<T>): OperatorFunction<unknown, T> {
  return (triggers) => defer(() => {
    let triggered = false;
    const attempt = defer(() => {
      triggered = false;
      return giveUpAfterTimeout(request()).pipe(catchError(() => EMPTY));
    });
    return triggers.pipe(
      tap(() => (triggered = true)),
      exhaustMap(() => attempt.pipe(repeat({ delay: () => (triggered ? of(0) : EMPTY) }))),
    );
  });
}

/// A timer and the return of the browser tab to view both start `fetch` again. A list in a background tab can catch up without a reload. A failed run does not clear the content on screen. Later ticks retry the run.
export function runReloadIntervalWhileTabVisible(fetch: () => Observable<unknown>, millisecondsBetweenVisibleReloads = 15_000): void {
  let lastReload = Date.now();
  const document = inject(DOCUMENT);
  merge(
    interval(millisecondsBetweenVisibleReloads),
    fromEvent(document, 'visibilitychange').pipe(filter(() => Date.now() - lastReload >= millisecondsBetweenVisibleReloads)),
  )
    .pipe(
      filter(() => document.visibilityState === 'visible'),
      tap(() => (lastReload = Date.now())),
      exhaustMap(() => giveUpAfterTimeout(fetch()).pipe(catchError(() => EMPTY))),
      takeUntilDestroyed(inject(DestroyRef)),
    )
    .subscribe();
}
