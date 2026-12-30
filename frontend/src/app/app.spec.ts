/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { DeferBlockState, TestBed } from '@angular/core/testing';
import { Component, signal } from '@angular/core';
import { Router, provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { Subject } from 'rxjs';
import { AppHeaderComponent } from '@shared/chrome/header/header.component';
import { App } from './app';
import { AuthService } from '@core/services/auth.service';
import { ConfigService } from '@core/services/config.service';
import { CommandPaletteComponent } from '@shared/chrome/command-palette/command-palette.component';
import { WhatsNewDialogComponent } from '@core/whats-new/whats-new-dialog.component';
import { YearlyRecapFullscreenSlideshowComponent } from '@core/yearly-instance-summary/yearly-recap-fullscreen-slideshow.component';

@Component({ template: 'page' })
class PageStub {}

let slowGuard = new Subject<boolean>();

describe('App', () => {
  beforeEach(async () => {
    await TestBed.configureTestingModule({
      imports: [App],
      providers: [
        provideRouter([
          { path: 'slow-plain', component: PageStub, canActivate: [() => slowGuard], data: { hideGradientLogo: true } },
          { path: '', component: PageStub },
          { path: 'bare', component: PageStub, data: { hideFooter: true } },
          { path: 'public', component: PageStub, data: { hideHeader: true, hideFooter: true } },
          { path: 'plain', component: PageStub, data: { hideGradientLogo: true } },
          { path: 'slow', component: PageStub, canActivate: [() => slowGuard] },
        ]),
        provideHttpClient(),
        provideHttpClientTesting(),
      ],
    }).compileComponents();
  });

  it('shows the footer only once the first page has rendered, and not on pages that hide it', async () => {
    const fixture = TestBed.createComponent(App);
    fixture.detectChanges();
    const footer = () => fixture.nativeElement.querySelector('gr-footer');
    expect(footer()).toBeNull();

    await TestBed.inject(Router).navigateByUrl('/');
    fixture.detectChanges();
    expect(footer()).not.toBeNull();

    await TestBed.inject(Router).navigateByUrl('/bare');
    fixture.detectChanges();
    expect(footer()).toBeNull();
  });

  it('shows no header on public pages that hide it, not even while the first page loads', async () => {
    const fixture = TestBed.createComponent(App);
    fixture.detectChanges();
    const header = () => fixture.nativeElement.querySelector('app-header');
    expect(header()).toBeNull();
    await TestBed.inject(Router).navigateByUrl('/public');
    fixture.detectChanges();
    expect(header()).toBeNull();
    expect(fixture.nativeElement.querySelector('gr-footer')).toBeNull();
    await TestBed.inject(Router).navigateByUrl('/');
    fixture.detectChanges();
    expect(header()).not.toBeNull();
  });

  it('loads the tools for signed-in users only on pages with a header', async () => {
    @Component({ selector: 'app-command-palette', template: '' })
    class CommandPaletteStub {}
    @Component({ selector: 'app-whats-new-dialog', template: '' })
    class WhatsNewDialogStub {}
    @Component({ selector: 'app-yearly-recap-fullscreen-slideshow', template: '' })
    class YearlyRecapStub {}
    @Component({ selector: 'app-header', template: '' })
    class HeaderStub {}
    TestBed.overrideComponent(App, {
      remove: { imports: [AppHeaderComponent, CommandPaletteComponent, WhatsNewDialogComponent, YearlyRecapFullscreenSlideshowComponent] },
      add: { imports: [HeaderStub, CommandPaletteStub, WhatsNewDialogStub, YearlyRecapStub] },
    });
    TestBed.overrideProvider(AuthService, { useValue: { isAuthenticated: signal(true) } });
    const fixture = TestBed.createComponent(App);
    const countToolsAfterIdle = async () => {
      fixture.detectChanges();
      for (const block of await fixture.getDeferBlocks()) await block.render(DeferBlockState.Complete);
      return fixture.nativeElement.querySelectorAll('app-command-palette, app-whats-new-dialog, app-yearly-recap-fullscreen-slideshow').length;
    };
    await TestBed.inject(Router).navigateByUrl('/public');
    expect(await countToolsAfterIdle()).toBe(0);
    await TestBed.inject(Router).navigateByUrl('/');
    expect(await countToolsAfterIdle()).toBe(3);
  });

  it('hides the logo behind the page only on routes that ask for it', async () => {
    const fixture = TestBed.createComponent(App);
    const isLogoHidden = () => document.body.classList.contains('hide-page-logo');
    fixture.detectChanges();
    expect(isLogoHidden()).toBe(true);
    await TestBed.inject(Router).navigateByUrl('/plain');
    fixture.detectChanges();
    expect(isLogoHidden()).toBe(true);

    await TestBed.inject(Router).navigateByUrl('/');
    fixture.detectChanges();
    expect(isLogoHidden()).toBe(false);
  });

  it('knows whether to show the logo while the first page still waits for its data', async () => {
    slowGuard = new Subject<boolean>();
    const fixture = TestBed.createComponent(App);
    const isLogoHidden = async (url: string) => {
      void TestBed.inject(Router).navigateByUrl(url);
      await new Promise((resolve) => setTimeout(resolve));
      fixture.detectChanges();
      return document.body.classList.contains('hide-page-logo');
    };
    expect(await isLogoHidden('/slow')).toBe(false);
    expect(await isLogoHidden('/slow-plain')).toBe(true);
  });

  it('render pages into the single main landmark for skip link focus', async () => {
    const fixture = TestBed.createComponent(App);
    await TestBed.inject(Router).navigateByUrl('/');
    fixture.detectChanges();
    const root = fixture.nativeElement as HTMLElement;
    const mains = root.querySelectorAll('main');
    expect(mains).toHaveLength(1);
    expect(mains[0].textContent).toContain('page');
    const skip = root.querySelector<HTMLAnchorElement>('.gr-skip-link')!;
    const event = new MouseEvent('click', { bubbles: true, cancelable: true });
    skip.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
    expect(document.activeElement).toBe(mains[0]);
  });

  it('moves focus to main after each client navigation but not on the first page load', async () => {
    const fixture = TestBed.createComponent(App);
    const router = TestBed.inject(Router);
    const main = () => fixture.nativeElement.querySelector('main') as HTMLElement;
    const outside = document.createElement('button');
    document.body.appendChild(outside);
    outside.focus();

    await router.navigateByUrl('/');
    await fixture.whenStable();
    expect(document.activeElement).toBe(outside);

    await router.navigateByUrl('/bare');
    await fixture.whenStable();
    expect(document.activeElement).toBe(main());
    outside.remove();
  });

  it('leaves focus inside the page when the page itself kept or set it', async () => {
    const fixture = TestBed.createComponent(App);
    const router = TestBed.inject(Router);
    await router.navigateByUrl('/');
    await fixture.whenStable();
    const field = document.createElement('input');
    fixture.nativeElement.querySelector('main').appendChild(field);
    field.focus();

    await router.navigateByUrl('/bare');
    await fixture.whenStable();
    expect(document.activeElement).toBe(field);
  });

  it('marks the main area busy and shows a spinner while the first page waits for its data', async () => {
    vi.useFakeTimers();
    slowGuard = new Subject<boolean>();
    const fixture = TestBed.createComponent(App);
    const main = () => fixture.nativeElement.querySelector('main') as HTMLElement;
    const navigation = TestBed.inject(Router).navigateByUrl('/slow');
    await vi.advanceTimersByTimeAsync(100);
    fixture.detectChanges();
    expect(main().querySelector('gr-loading-spinner')).toBeNull();

    await vi.advanceTimersByTimeAsync(300);
    fixture.detectChanges();
    expect(main().getAttribute('aria-busy')).toBe('true');
    expect(main().textContent).toContain('Loading page...');

    slowGuard.next(true);
    slowGuard.complete();
    await navigation;
    fixture.detectChanges();
    expect(main().getAttribute('aria-busy')).toBeNull();
    expect(main().querySelector('gr-loading-spinner')).toBeNull();
    expect(main().textContent).toContain('page');
    vi.useRealTimers();
  });

  it('Load failures of server settings replace the page with a reload screen.', async () => {
    TestBed.overrideProvider(ConfigService, { useValue: { serverConfigFetchFailedAfterRetries: () => true, backendVersion: '' } });
    const fixture = TestBed.createComponent(App);
    await TestBed.inject(Router).navigateByUrl('/');
    fixture.detectChanges();
    const root = fixture.nativeElement as HTMLElement;
    expect(root.querySelector('gr-empty-state')?.textContent).toContain('Cannot Connect to Server');
    expect(root.querySelector('app-header')).toBeNull();
    expect(root.querySelector('router-outlet')).toBeNull();
  });

  it('names the deployed commit next to the version in the footer', async () => {
    Object.assign(TestBed.inject(ConfigService), { backendVersion: '2.0.1', backendCommit: '455a55591f5f49fe6251d936cdc94d44a7c87df5' });
    const fixture = TestBed.createComponent(App);
    await TestBed.inject(Router).navigateByUrl('/');
    fixture.detectChanges();
    expect(fixture.nativeElement.querySelector('gr-footer').textContent).toContain('v2.0.1 · 455a5559');
  });
});
