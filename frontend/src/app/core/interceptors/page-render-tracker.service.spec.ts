/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { Router, provideRouter } from '@angular/router';
import { Subject } from 'rxjs';
import { PageRenderTracker } from './page-render-tracker.service';

@Component({ template: '' })
class BlankPage {}

describe('PageRenderTracker', () => {
  let tracker: PageRenderTracker;
  let router: Router;
  let slowPage: Subject<boolean>;

  beforeEach(() => {
    slowPage = new Subject<boolean>();
    TestBed.configureTestingModule({
      providers: [provideRouter([
        { path: 'page', component: BlankPage },
        { path: 'customer', component: BlankPage, data: { showErrorsInPage: true }, canActivate: [() => slowPage] },
      ])],
    });
    tracker = TestBed.inject(PageRenderTracker);
    router = TestBed.inject(Router);
  });

  it('treats the time before the first render of the app as page rendering', () => {
    expect(tracker.isPageStillRendering()).toBe(true);
    TestBed.tick();
    expect(tracker.isPageStillRendering()).toBe(false);
  });

  it('keeps page rendering after a navigation ends until the next render', async () => {
    TestBed.tick();
    await router.navigateByUrl('/page');
    expect(router.currentNavigation()).toBeNull();
    expect(tracker.isPageStillRendering()).toBe(true);
    TestBed.tick();
    expect(tracker.isPageStillRendering()).toBe(false);
  });

  it('knows a page that shows errors itself while it opens and until another page opens', async () => {
    await router.navigateByUrl('/page');
    expect(tracker.isPageShowingErrors()).toBe(false);
    const opened = router.navigateByUrl('/customer');
    await new Promise((resolve) => setTimeout(resolve));
    expect(router.url).toBe('/page');
    expect(tracker.isPageShowingErrors()).toBe(true);
    slowPage.next(true);
    slowPage.complete();
    await opened;
    expect(tracker.isPageShowingErrors()).toBe(true);
    await router.navigateByUrl('/page');
    expect(tracker.isPageShowingErrors()).toBe(false);
  });
});
