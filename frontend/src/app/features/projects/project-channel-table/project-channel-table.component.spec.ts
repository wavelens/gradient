/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { NEVER, Observable, of, throwError } from 'rxjs';
import type { ProjectResponse, TaskChannelSummary } from '@core/models';
import { ProjectsService } from '@core/services/projects.service';
import { CurrentTimeSignal, serverTime } from '@shared/text';
import { ProjectChannelTable } from './project-channel-table.component';

const NOW = serverTime('2026-12-04T12:00:00').getTime();

const STABLE: TaskChannelSummary = {
  name: 'stable',
  display_name: 'Stable',
  channel_branch: 'main',
  url: 'https://gradient.example/channel/acme/stable',
  current_update: {
    id: 'u1',
    evaluation: 'e1',
    commit: 'a1b2c3d4e5f6',
    advanced_at: new Date(NOW - 15 * 24 * 60 * 60 * 1000).toISOString(),
    has_default_nix: true,
  },
  latest_evaluation: { id: 'e2', commit: 'f9e8d7c6b5a4', status: 'Failed', created_at: new Date(NOW).toISOString(), total_builds: 140, failed_builds: 2 },
};

const NEXT: TaskChannelSummary = {
  name: 'next',
  display_name: 'Next',
  channel_branch: 'next',
  url: 'https://gradient.example/channel/acme/next',
  current_update: null,
  latest_evaluation: null,
};

function render(response: () => Observable<TaskChannelSummary[]>, enableNixChannels = true) {
  const listPublishedChannels = vi.fn(response);
  TestBed.configureTestingModule({
    imports: [ProjectChannelTable],
    providers: [
      provideRouter([]),
      { provide: ProjectsService, useValue: { listPublishedChannels } },
      { provide: CurrentTimeSignal, useValue: { currentTimeMilliseconds: signal(NOW).asReadonly() } },
    ],
  });
  const fixture = TestBed.createComponent(ProjectChannelTable);
  fixture.componentRef.setInput('project', { name: 'acme', enable_nix_channels: enableNixChannels } as ProjectResponse);
  fixture.detectChanges();
  return { fixture, root: fixture.nativeElement as HTMLElement, listPublishedChannels };
}

describe('ProjectChannelTable', () => {
  it('stays hidden when the project has no channel task', () => {
    const { root, listPublishedChannels } = render(() => of([]));
    expect(listPublishedChannels).toHaveBeenCalledWith('acme');
    expect(root.querySelector('h2')).toBeNull();
  });

  it('lists every channel of the project from one request', () => {
    const { root, listPublishedChannels } = render(() => of([NEXT, STABLE]));
    expect(listPublishedChannels).toHaveBeenCalledTimes(1);
    expect(root.querySelector('h2')?.textContent).toBe('Published channels');
    const rows = Array.from(root.querySelectorAll('tbody tr'));
    expect(rows).toHaveLength(2);
    expect(rows[0].querySelectorAll('td')[1].textContent?.trim()).toBe('never');
    const stable = rows[1].querySelectorAll('td');
    expect(stable[0].textContent?.trim()).toBe('Stable');
    expect(stable[0].querySelector('a')?.getAttribute('href')).toBe('/project/acme/task/stable');
    expect(stable[1].querySelector('.badge')?.classList).toContain('is-danger');
    expect(stable[2].textContent?.trim()).toBe('a1b2c3d4');
    expect(stable[3].querySelector('gr-eval-status-badge')).not.toBeNull();
    expect(root.querySelector('[data-testid="channels-unavailable"]')).toBeNull();
  });

  it('shows a failed request as unavailable and not as a channel that never advanced', () => {
    const { root } = render(() => throwError(() => new Error('offline')));
    expect(root.querySelector('[data-testid="channels-unavailable"]')?.textContent).toContain('Published channels unavailable.');
    expect(root.querySelector('tbody')).toBeNull();
    expect(root.textContent).not.toContain('never');
  });

  it('keeps the last loaded channels when a reload fails and loads them again on Retry', () => {
    let fail = false;
    const { fixture, root, listPublishedChannels } = render(() => (fail ? throwError(() => new Error('offline')) : of([STABLE])));
    fail = true;
    fixture.componentInstance.retryChannelList();
    fixture.detectChanges();
    expect(root.querySelector('[data-testid="channels-unavailable"]')?.textContent).toContain('Showing the last loaded state.');
    expect(root.querySelectorAll('tbody tr')).toHaveLength(1);

    fail = false;
    root.querySelector<HTMLButtonElement>('[data-testid="channels-unavailable"] button')?.click();
    fixture.detectChanges();
    expect(listPublishedChannels).toHaveBeenCalledTimes(3);
    expect(root.querySelector('[data-testid="channels-unavailable"]')).toBeNull();
  });

  it('drops the unavailable note of the previous project when the project changes', () => {
    let response: () => Observable<TaskChannelSummary[]> = () => throwError(() => new Error('offline'));
    const { fixture, root } = render(() => response());
    expect(root.querySelector('[data-testid="channels-unavailable"]')).not.toBeNull();

    response = () => NEVER;
    fixture.componentRef.setInput('project', { name: 'other', enable_nix_channels: true } as ProjectResponse);
    fixture.detectChanges();
    expect(root.querySelector('[data-testid="channels-unavailable"]')).toBeNull();
  });

  it('shows nothing for a failed request while the project has Nix channels off and no channel was loaded', () => {
    const { root } = render(() => throwError(() => new Error('offline')), false);
    expect(root.querySelector('h2')).toBeNull();
  });
});
