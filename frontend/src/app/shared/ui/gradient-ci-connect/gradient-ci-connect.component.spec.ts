/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { NEVER, Observable, of, throwError } from 'rxjs';
import { GradientCiConnectComponent } from './gradient-ci-connect.component';
import { ConfigService } from '@core/services/config.service';
import { WorkersService } from '@core/services/workers.service';
import { WorkerConnection, ConnectionScope } from '@core/models';

type StatusOf = (workerId: string) => Observable<WorkerConnection | undefined>;

function setup(
  scope: ConnectionScope,
  statusOf: StatusOf,
  connectGradientCi: () => Observable<{ worker_id: string }> = vi.fn(() => of({ worker_id: 'g1' })),
  pasteToken = true,
) {
  TestBed.configureTestingModule({
    imports: [GradientCiConnectComponent],
    providers: [
      { provide: ConfigService, useValue: { gradientCiUrl: 'https://servers.gradient.ci', serveUrl: globalThis.location.origin } },
      { provide: WorkersService, useValue: { connectGradientCi } },
    ],
  });
  const fixture = TestBed.createComponent(GradientCiConnectComponent);
  fixture.componentRef.setInput('scope', scope);
  if (scope === 'team') fixture.componentRef.setInput('team', 'platform');
  fixture.componentRef.setInput('label', 'ci.example.com');
  fixture.componentRef.setInput('statusOf', statusOf);
  fixture.componentRef.setInput('visible', true);
  fixture.detectChanges();
  const component = fixture.componentInstance;
  if (pasteToken) {
    component.token = 'gci1_0199a0b1-c2d3-7e4f-8a6b-9c0d1e2f3a4b_s3cret';
    component.submit();
  }
  return { fixture, component, connectGradientCi };
}

describe('GradientCiConnectComponent', () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  function openedShop(scope: ConnectionScope) {
    vi.stubGlobal('open', vi.fn());
    const ctx = setup(scope, vi.fn(() => of(undefined)), undefined, false);
    ctx.component.openShop();
    return ctx;
  }

  function shopSays(origin: string, data: unknown) {
    window.dispatchEvent(new MessageEvent('message', { origin, data }));
  }

  it('passes the server origin and the target to the shop', () => {
    openedShop('team');
    const url = new URL((window.open as ReturnType<typeof vi.fn>).mock.calls[0][0]);
    expect(url.searchParams.get('server')).toBe(globalThis.location.origin);
    expect(url.searchParams.get('team')).toBe('platform');
  });

  it('finishes a team connection when the shop reports the connection', () => {
    const { component } = openedShop('team');
    const changed = vi.fn();
    component.changed.subscribe(changed);

    shopSays('https://servers.gradient.ci', { type: 'gradient-ci-connected' });

    expect(component.notice()).not.toBeNull();
    expect(changed).toHaveBeenCalledOnce();
  });

  it('polls the worker the shop reports for a project connection', () => {
    const statusOf = vi.fn(() => of({ connected: false }));
    vi.stubGlobal('open', vi.fn());
    const { component } = setup('project', statusOf, undefined, false);
    component.openShop();

    shopSays('https://evil.example', { type: 'gradient-ci-connected', worker_id: 'g9' });
    vi.advanceTimersByTime(3_000);
    expect(statusOf).not.toHaveBeenCalled();

    shopSays('https://servers.gradient.ci', { type: 'gradient-ci-connected', worker_id: 'g9' });
    vi.advanceTimersByTime(3_000);

    expect(component.waiting()).toBe(true);
    expect(statusOf).toHaveBeenCalledWith('g9');
  });

  it('closes a project dialog when the shop message carries no worker id', () => {
    const { component } = openedShop('project');
    const changed = vi.fn();
    component.changed.subscribe(changed);

    shopSays('https://servers.gradient.ci', { type: 'gradient-ci-connected' });

    expect(changed).toHaveBeenCalledOnce();
    expect(component.visible()).toBe(false);
  });

  it('ignores the shop message from another origin or of another type', () => {
    const { component } = openedShop('team');

    shopSays('https://evil.example', { type: 'gradient-ci-connected' });
    shopSays('https://servers.gradient.ci', { type: 'other' });

    expect(component.notice()).toBeNull();
    expect(component.visible()).toBe(true);
  });

  it('stops listening once the dialog is closed', () => {
    const { component } = openedShop('team');
    component.close();

    shopSays('https://servers.gradient.ci', { type: 'gradient-ci-connected' });

    expect(component.notice()).toBeNull();
  });

  it('keeps polling through a failed status request and gives up after 30 s', () => {
    let calls = 0;
    const statusOf = vi.fn(() => (++calls === 1 ? throwError(() => new Error('502')) : of({ connected: false })));
    const { component } = setup('project', statusOf);

    vi.advanceTimersByTime(6_000);
    expect(component.waiting()).toBe(true);
    expect(statusOf).toHaveBeenCalledTimes(2);

    vi.advanceTimersByTime(30_000);
    expect(component.waiting()).toBe(false);
    expect(component.errorMessage()).not.toBeNull();
  });

  it('stops polling when the dialog is closed from its header', () => {
    const statusOf = vi.fn(() => of({ connected: false }));
    const { fixture, component } = setup('project', statusOf);

    const closeButtons = [...document.querySelectorAll('.gr-dialog button')].filter((b) => /close/i.test(b.getAttribute('aria-label') ?? b.textContent ?? ''));
    expect(closeButtons).toHaveLength(1);
    document.querySelector<HTMLButtonElement>('.gr-dialog__close')!.click();
    fixture.detectChanges();
    vi.advanceTimersByTime(10_000);

    expect(component.waiting()).toBe(false);
    expect(component.visible()).toBe(false);
    expect(statusOf).not.toHaveBeenCalled();
  });

  it('stays open and sends one request while the token is submitted', () => {
    const connect = vi.fn(() => NEVER);
    const { fixture, component } = setup('project', vi.fn(() => of(undefined)), connect);
    fixture.detectChanges();
    const panel = document.querySelector('.gr-dialog') as HTMLElement;
    panel.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }));
    (document.querySelector('.gr-dialog-backdrop') as HTMLElement).click();
    component.submit();
    fixture.detectChanges();
    expect(component.visible()).toBe(true);
    expect(panel.getAttribute('aria-busy')).toBe('true');
    expect(connect).toHaveBeenCalledOnce();
  });

  it('finishes a team connection with a notice instead of waiting for a dial', () => {
    const statusOf = vi.fn(() => of(undefined));
    const { component, connectGradientCi } = setup('team', statusOf);

    expect(connectGradientCi).toHaveBeenCalledWith(expect.objectContaining({ scope: 'team', team: 'platform' }));

    vi.advanceTimersByTime(40_000);

    expect(statusOf).not.toHaveBeenCalled();
    expect(component.waiting()).toBe(false);
    expect(component.errorMessage()).toBeNull();
    expect(component.notice()).not.toBeNull();
  });
});
