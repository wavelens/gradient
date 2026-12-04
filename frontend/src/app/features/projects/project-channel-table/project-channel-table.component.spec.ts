/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { of, throwError } from 'rxjs';
import type { TaskChannelResponse, TaskResponse } from '@core/models';
import { TasksService } from '@core/services/tasks.service';
import { CurrentTimeSignal, serverTime } from '@shared/text';
import { ProjectChannelTable } from './project-channel-table.component';

const NOW = serverTime('2026-12-04T12:00:00').getTime();

function task(name: string, kind: TaskResponse['kind']): TaskResponse {
  return { id: name, name, display_name: name.toUpperCase(), kind, channel_branch: kind === 'build_only' ? null : 'main' } as TaskResponse;
}

const STABLE_CHANNEL: TaskChannelResponse = {
  url: 'https://gradient.example/channel/acme/stable',
  channel_branch: 'main',
  current_update: {
    id: 'u1',
    evaluation: 'e1',
    commit: 'a1b2c3d4e5f6',
    advanced_at: new Date(NOW - 15 * 24 * 60 * 60 * 1000).toISOString(),
    has_default_nix: true,
  },
  latest_evaluation: { id: 'e2', commit: 'f9e8d7c6b5a4', status: 'Failed', created_at: new Date(NOW).toISOString() },
  history: [],
  last_failure: null,
};

function render(tasks: TaskResponse[]) {
  const getTaskChannel = vi.fn((_project: string, name: string) =>
    name === 'stable' ? of(STABLE_CHANNEL) : throwError(() => new Error('not found')),
  );
  TestBed.configureTestingModule({
    imports: [ProjectChannelTable],
    providers: [
      provideRouter([]),
      { provide: TasksService, useValue: { getTaskChannel } },
      { provide: CurrentTimeSignal, useValue: { currentTimeMilliseconds: signal(NOW).asReadonly() } },
    ],
  });
  const fixture = TestBed.createComponent(ProjectChannelTable);
  fixture.componentRef.setInput('project', 'acme');
  fixture.componentRef.setInput('tasks', tasks);
  fixture.detectChanges();
  return { root: fixture.nativeElement as HTMLElement, getTaskChannel };
}

describe('ProjectChannelTable', () => {
  it('stays hidden and asks nothing when the project has no channel task', () => {
    const { root, getTaskChannel } = render([task('build', 'build_only')]);
    expect(root.querySelector('h2')).toBeNull();
    expect(getTaskChannel).not.toHaveBeenCalled();
  });

  it('lists one row per channel task with age, commit and newest evaluation status', () => {
    const { root, getTaskChannel } = render([task('build', 'build_only'), task('stable', 'build_and_publish_channel'), task('next', 'build_and_publish_channel')]);
    expect(getTaskChannel).toHaveBeenCalledTimes(2);
    expect(root.querySelector('h2')?.textContent).toBe('Channels');
    const rows = Array.from(root.querySelectorAll('tbody tr'));
    expect(rows).toHaveLength(2);
    const stable = rows[0].querySelectorAll('td');
    expect(stable[0].textContent?.trim()).toBe('STABLE');
    expect(stable[1].querySelector('.badge')?.classList).toContain('is-danger');
    expect(stable[2].textContent?.trim()).toBe('a1b2c3d4');
    expect(stable[3].querySelector('gr-eval-status-badge')).not.toBeNull();
    expect(rows[1].querySelectorAll('td')[1].textContent?.trim()).toBe('never');
  });
});
