/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { describe, expect, it } from 'vitest';
import { connectWaitState, gradientCiConnectUrl, gradientCiEntry } from './gradient-ci.model';
import type { ProjectWorkerEntry } from './api.generated';

function worker(overrides: Partial<ProjectWorkerEntry>): ProjectWorkerEntry {
  return {
    worker_id: 'w1',
    display_name: 'Builder',
    registered_at: '2026-01-01T00:00:00',
    active: true,
    gradient_ci: false,
    connected: false,
    enable_network: true,
    enable_secrets: true,
    enable_exec: false,
    enable_eval: true,
    enable_build: true,
    can_manage_workers: false,
    max_added_workers: 50,
    requested_by_admin: false,
    ...overrides,
  };
}

describe('gradientCiEntry', () => {
  const registration = worker({ worker_id: 'g1', gradient_ci: true });
  const ofTeam = worker({ worker_id: 'g2', gradient_ci: true, team: 'platform' });

  it('offers Connect when nothing is connected', () => {
    expect(gradientCiEntry(true, [worker({})])).toEqual({ state: 'connect', worker: null });
  });

  it('shows a project connection and a team connection as connected', () => {
    expect(gradientCiEntry(true, [registration]).state).toBe('connected');
    expect(gradientCiEntry(true, [ofTeam])).toEqual({ state: 'connected', worker: ofTeam });
  });

  it('takes the connection itself, never a worker that it added', () => {
    const added = worker({ worker_id: 'a1', gradient_ci: true, via: { worker_id: 'g1', display_name: 'Gradient.CI Servers' } });
    expect(gradientCiEntry(true, [added, registration]).worker).toBe(registration);
    expect(gradientCiEntry(true, [added]).state).toBe('connect');
  });

  it('hides the offer when the option is off', () => {
    expect(gradientCiEntry(false, []).state).toBe('hidden');
  });

  it('keeps a connection listed when the option is off', () => {
    expect(gradientCiEntry(false, [registration])).toEqual({ state: 'connected', worker: registration });
  });
});

describe('gradientCiConnectUrl', () => {
  it('opens /connect with the scope and the label', () => {
    expect(gradientCiConnectUrl('https://servers.gradient.ci', 'project', 'ci.example.com / acme')).toBe(
      'https://servers.gradient.ci/connect?scope=project&label=ci.example.com+%2F+acme',
    );
  });
});

describe('connectWaitState', () => {
  it('is online as soon as the worker is connected', () => {
    expect(connectWaitState({ connected: true }, 1_000)).toBe('online');
  });

  it('waits up to 30 s, then reports offline', () => {
    expect(connectWaitState(undefined, 29_999)).toBe('waiting');
    expect(connectWaitState({ connected: false }, 30_000)).toBe('offline');
  });
});
