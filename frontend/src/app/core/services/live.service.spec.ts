/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { Subscription } from 'rxjs';
import { vi } from 'vitest';
import { LiveService, createResyncOnLiveSocketReconnectCallback } from './live.service';
import { environment } from '@environments/environment';
import { apiPath } from './api-path';
import { AuthService } from './auth.service';

class FakeWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  static instances: FakeWebSocket[] = [];

  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  onclose: ((e: { code: number }) => void) | null = null;
  closed = false;

  constructor(public url: string) {
    FakeWebSocket.instances.push(this);
  }

  emit(data: string): void {
    this.onmessage?.({ data });
  }

  close(): void {
    this.closed = true;
    this.readyState = FakeWebSocket.CLOSED;
  }
}

describe('LiveService', () => {
  const reloadUser = vi.fn();
  let service: LiveService;
  let sub: Subscription | undefined;
  const realWs = globalThis.WebSocket;

  beforeEach(() => {
    FakeWebSocket.instances = [];
    (globalThis as unknown as { WebSocket: unknown }).WebSocket = FakeWebSocket;
    TestBed.configureTestingModule({ providers: [{ provide: AuthService, useValue: { reloadUser } }] });
    service = TestBed.inject(LiveService);
  });

  afterEach(() => {
    sub?.unsubscribe();
    sub = undefined;
    (globalThis as unknown as { WebSocket: unknown }).WebSocket = realWs;
  });

  it('builds a ws(s) url from the page protocol/host and the api path', () => {
    sub = service.connect(apiPath`evals/abc/live`).subscribe();
    const ws = FakeWebSocket.instances[0];
    const proto = location.protocol === 'https:' ? 'wss' : 'ws';
    expect(ws.url).toBe(`${proto}://${location.host}${environment.apiUrl}/evals/abc/live`);
  });

  it('emits a parsed JSON frame to subscribers', () => {
    const frames: unknown[] = [];
    sub = service.connect(apiPath`board/cache/live`).subscribe((f) => frames.push(f));
    const frame = { event: 'cache.changed', at: '2026-09-26T12:00:00Z', content: {} };
    FakeWebSocket.instances[0].emit(JSON.stringify(frame));
    expect(frames).toEqual([frame]);
  });

  it('stops reconnecting and checks the session once the server ends the access', () => {
    vi.useFakeTimers();
    try {
      let completed = false;
      sub = service.connect(apiPath`board/cache/live`).subscribe({ complete: () => (completed = true) });
      FakeWebSocket.instances[0].onclose?.({ code: 1008 });
      vi.advanceTimersByTime(60_000);
      expect(completed).toBe(true);
      expect(reloadUser).toHaveBeenCalledTimes(1);
      expect(FakeWebSocket.instances).toHaveLength(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it('ignores malformed frames', () => {
    const frames: unknown[] = [];
    sub = service.connect(apiPath`board/cache/live`).subscribe((f) => frames.push(f));
    const ws = FakeWebSocket.instances[0];
    ws.emit('not json {');
    const frame = { event: 'build.status_changed', at: '2026-09-26T12:00:00Z', content: {} };
    ws.emit(JSON.stringify(frame));
    expect(frames).toEqual([frame]);
  });

  it('reports each open and drop, then reconnects', () => {
    vi.useFakeTimers();
    const states: boolean[] = [];
    sub = service.connect(apiPath`board/live`, (connected) => states.push(connected)).subscribe();
    FakeWebSocket.instances[0].onopen?.();
    FakeWebSocket.instances[0].onclose?.({ code: 1006 });
    vi.advanceTimersByTime(1000);
    FakeWebSocket.instances[1].onopen?.();
    expect(states).toEqual([true, false, true]);
    vi.useRealTimers();
  });

  it('resyncs on every reopen after a drop, never on the first open', () => {
    const resync = vi.fn();
    const states: boolean[] = [];
    const onChange = createResyncOnLiveSocketReconnectCallback(resync, (connected) => states.push(connected));
    onChange(true);
    expect(resync).not.toHaveBeenCalled();
    onChange(false);
    onChange(false);
    onChange(true);
    onChange(false);
    onChange(true);
    expect(resync).toHaveBeenCalledTimes(2);
    expect(states).toEqual([true, false, false, true, false, true]);
  });

  it('closes the socket on unsubscribe', () => {
    sub = service.connect(apiPath`tasks/o/p/live`).subscribe();
    const ws = FakeWebSocket.instances[0];
    expect(ws.closed).toBe(false);
    sub.unsubscribe();
    sub = undefined;
    expect(ws.closed).toBe(true);
  });
});
