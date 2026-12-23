/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { DOCUMENT, Injector, runInInjectionContext } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { provideRouter, RedirectCommand, Router } from '@angular/router';
import { ApiError } from '@core/services/api.service';
import { routes } from '../../app.routes';
import { isScriptLoadError, reloadOnMissingScript } from './reload-on-missing-script';

const MISSING_SCRIPT = new TypeError('Failed to fetch dynamically imported module: https://ci.example.org/chunk-A.js');

function browserAt(address: string) {
  const stored = new Map<string, string>();
  const location = {
    ...splitAddress(address),
    assign: vi.fn(),
    reload: vi.fn(),
  };
  const sessionStorage = {
    getItem: (key: string) => stored.get(key) ?? null,
    setItem: (key: string, value: string) => stored.set(key, value),
  };
  const injector = Injector.create({
    parent: TestBed.inject(Injector),
    providers: [{ provide: DOCUMENT, useValue: { defaultView: { location, sessionStorage } } }],
  });
  const fail = (error: unknown, url: string) =>
    runInInjectionContext(injector, () => reloadOnMissingScript({ error, url }));
  return { location, fail };
}

function splitAddress(address: string) {
  const { pathname, search, hash } = new URL(address, 'https://ci.example.org');
  return { pathname, search, hash };
}

function targetPage(outcome: RedirectCommand | void): string | undefined {
  return outcome instanceof RedirectCommand ? TestBed.inject(Router).serializeUrl(outcome.redirectTo) : undefined;
}

describe('reloadOnMissingScript', () => {
  beforeEach(() => TestBed.configureTestingModule({ providers: [provideRouter([])] }));
  afterEach(() => vi.useRealTimers());

  it('opens the wanted page with a full page load when a script file is missing', () => {
    const { location, fail } = browserAt('/projects');
    expect(fail(MISSING_SCRIPT, '/caches')).toBeUndefined();
    expect(location.assign).toHaveBeenCalledExactlyOnceWith('/caches');
  });

  it('reloads the page when the address with its fragment stays the same', () => {
    const { location, fail } = browserAt('/evaluations/e/log#L42');
    fail(MISSING_SCRIPT, '/evaluations/e/log#L42');
    expect(location.reload).toHaveBeenCalledOnce();
    expect(location.assign).not.toHaveBeenCalled();
  });

  it('shows the error page when the script file is still missing after the reload', () => {
    const { location, fail } = browserAt('/projects');
    fail(MISSING_SCRIPT, '/caches');
    expect(targetPage(fail(MISSING_SCRIPT, '/caches'))).toBe('/error/500?from=%2Fcaches');
    expect(location.assign).toHaveBeenCalledOnce();
  });

  it('reloads again after the next upgrade', () => {
    vi.useFakeTimers();
    const { location, fail } = browserAt('/projects');
    fail(MISSING_SCRIPT, '/caches');
    vi.advanceTimersByTime(60 * 60 * 1000);
    fail(MISSING_SCRIPT, '/caches');
    expect(location.assign).toHaveBeenCalledTimes(2);
  });

  it('stays on the page when the server is unreachable or an error page fails', () => {
    const { location, fail } = browserAt('/projects');
    expect(fail(new ApiError('down', 503), '/caches')).toBeUndefined();
    expect(fail(new Error('broken'), '/error/500?from=%2Fcaches')).toBeUndefined();
    expect(location.assign).not.toHaveBeenCalled();
  });

  it('shows the error page for every other error', () => {
    expect(targetPage(browserAt('/projects').fail(new Error('broken'), '/caches'))).toBe('/error/500?from=%2Fcaches');
  });
});

describe('isScriptLoadError', () => {
  it.each([
    'Failed to fetch dynamically imported module: https://ci.example.org/chunk-A.js',
    'error loading dynamically imported module: https://ci.example.org/chunk-A.js',
    'Importing a module script failed.',
    "'text/html' is not a valid JavaScript MIME type.",
  ])('knows the message "%s"', (message) => {
    expect(isScriptLoadError(new TypeError(message))).toBe(true);
  });

  it('ignores other type errors', () => {
    expect(isScriptLoadError(new TypeError('x is undefined'))).toBe(false);
  });
});

describe('error page routes', () => {
  it('need no further script file', () => {
    const errorRoutes = routes.filter((route) => route.path?.startsWith('error/') || route.path === '**');
    expect(errorRoutes).toHaveLength(8);
    expect(errorRoutes.filter((route) => !route.component)).toEqual([]);
  });
});
