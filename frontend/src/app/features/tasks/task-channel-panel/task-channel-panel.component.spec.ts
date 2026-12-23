/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { of } from 'rxjs';
import type { CacheSubscriptionItem, ChannelUpdate, TaskChannelResponse, TaskDetailsResponse } from '@core/models';
import { TasksService } from '@core/services/tasks.service';
import { ProjectsService } from '@core/services/projects.service';
import { CachesService } from '@core/services/caches.service';
import { ConfigService } from '@core/services/config.service';
import { CurrentTimeSignal, serverTime } from '@shared/text';
import { TaskChannelPanelComponent } from './task-channel-panel.component';
import { channelAgeSeverity } from './channel-age';

const NOW = serverTime('2026-12-04T12:00:00').getTime();
const HOUR_MS = 60 * 60 * 1000;

function isoHoursAgo(hours: number): string {
  return new Date(NOW - hours * HOUR_MS).toISOString();
}

function update(id: string, commit: string, hoursAgo: number, extra: Partial<ChannelUpdate> = {}): ChannelUpdate {
  return { id, evaluation: `eval-${id}`, commit, advanced_at: isoHoursAgo(hoursAgo), has_default_nix: true, tarball_url: null, ...extra };
}

function channelResponse(extra: Partial<TaskChannelResponse> = {}): TaskChannelResponse {
  const current = update('u2', 'a1b2c3d4e5f6', 3);
  return {
    url: 'https://gradient.example/channel/acme/stable',
    channel_branch: 'main',
    current_update: current,
    latest_evaluation: { id: 'eval-u2', commit: 'a1b2c3d4e5f6', status: 'Completed', created_at: isoHoursAgo(4), total_builds: 140, failed_builds: 0 },
    history: [current, update('u1', '77aa0b1c2d3e', 48)],
    last_failure: null,
    ...extra,
  };
}

function heldBack(root: HTMLElement): string | undefined {
  return root.querySelector('[data-testid="channel-held-back"]')?.textContent?.replace(/\s+/g, ' ').trim();
}

function copyFieldValues(root: HTMLElement): string {
  return Array.from(root.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>('.copy-field__input'))
    .map((field) => field.value)
    .join('\n');
}

function render(channel: TaskChannelResponse, permissions: TaskDetailsResponse['permissions'] = [], caches: CacheSubscriptionItem[] = []) {
  const getTaskChannel = vi.fn(() => of(channel));
  const getSubscribedCaches = vi.fn(() => of(caches));
  TestBed.configureTestingModule({
    imports: [TaskChannelPanelComponent],
    providers: [
      provideRouter([]),
      { provide: TasksService, useValue: { getTaskChannel } },
      { provide: ProjectsService, useValue: { getSubscribedCaches } },
      { provide: CachesService, useValue: { getCache: (name: string) => of({ public_key: `${name}-1:key` }) } },
      { provide: ConfigService, useValue: { serveUrl: 'https://gradient.example' } },
      { provide: CurrentTimeSignal, useValue: { currentTimeMilliseconds: signal(NOW).asReadonly() } },
    ],
  });
  const fixture = TestBed.createComponent(TaskChannelPanelComponent);
  fixture.componentRef.setInput('project', 'acme');
  fixture.componentRef.setInput('task', { name: 'stable', permissions } as unknown as TaskDetailsResponse);
  fixture.detectChanges();
  return { root: fixture.nativeElement as HTMLElement, getTaskChannel, getSubscribedCaches };
}

describe('channelAgeSeverity', () => {
  it('colours a channel by the age of its last update', () => {
    expect(channelAgeSeverity(isoHoursAgo(3), NOW)).toBe('success');
    expect(channelAgeSeverity(isoHoursAgo(5 * 24), NOW)).toBe('warning');
    expect(channelAgeSeverity(isoHoursAgo(12 * 24), NOW)).toBe('danger');
  });
});

describe('TaskChannelPanelComponent', () => {
  it('shows the current update with an age badge coloured as fresh', () => {
    const { root, getTaskChannel } = render(channelResponse());
    expect(getTaskChannel).toHaveBeenCalledWith('acme', 'stable');
    const age = root.querySelector('[data-testid="channel-age"]')!;
    expect(age.textContent?.trim()).toBe('3h ago');
    expect(age.querySelector('.badge')?.classList).toContain('is-success');
    expect(root.querySelector('[data-testid="channel-current-update"]')?.textContent).toContain('commit a1b2c3d4');
  });

  it('colours an old channel as old', () => {
    const { root } = render(channelResponse({ current_update: update('u3', 'a1b2c3d4e5f6', 20 * 24) }));
    expect(root.querySelector('[data-testid="channel-age"] .badge')?.classList).toContain('is-danger');
  });

  it('offers the nix-channel command and the flake input line for the channel URL', () => {
    const text = copyFieldValues(render(channelResponse()).root);
    expect(text).toContain('nix-channel --add https://gradient.example/channel/acme/stable stable');
    expect(text).toContain('inputs.stable = { url = "https://gradient.example/channel/acme/stable/nixexprs.tar.xz"; flake = false; };');
  });

  it('notes a tarball without default.nix only when the current update has none', () => {
    expect(render(channelResponse()).root.querySelector('[data-testid="channel-no-default-nix"]')).toBeNull();
    TestBed.resetTestingModule();
    const { root } = render(channelResponse({ current_update: update('u3', 'a1b2c3d4e5f6', 1, { has_default_nix: false }) }));
    expect(root.querySelector('[data-testid="channel-no-default-nix"]')?.textContent).toContain('flake input');
  });

  it('says the channel is held back when the newest evaluation of the branch failed', () => {
    const { root } = render(
      channelResponse({ latest_evaluation: { id: 'eval-9', commit: 'f9e8d7c6b5a4', status: 'Failed', created_at: isoHoursAgo(1), total_builds: 0, failed_builds: 0 } }),
    );
    expect(heldBack(root)).toBe('channel held back');
  });

  it('counts the failed builds that hold the channel back', () => {
    const { root } = render(
      channelResponse({ latest_evaluation: { id: 'eval-9', commit: 'f9e8d7c6b5a4', status: 'Completed', created_at: isoHoursAgo(1), total_builds: 140, failed_builds: 2 } }),
    );
    expect(heldBack(root)).toBe('2 of 140 builds failed, channel held back');
  });

  it('shows the last publish failure and the history of updates', () => {
    const { root } = render(
      channelResponse({ last_failure: { error: 'storage unavailable', attempts: 3, next_attempt_at: isoHoursAgo(-1), failed_at: null } }),
    );
    expect(root.querySelector('[data-testid="channel-last-failure"]')?.textContent).toContain('3 attempts: storage unavailable');
    expect(root.querySelectorAll('.channel-history li')).toHaveLength(2);
  });

  it('explains an empty channel before its first update', () => {
    const { root } = render(channelResponse({ current_update: null, history: [], latest_evaluation: null }));
    expect(root.querySelector('[data-testid="channel-current-update"]')?.textContent).toContain('No updates yet');
    expect(root.querySelector('[data-testid="channel-age"]')).toBeNull();
  });

  it('lists substituters and keys of the caches the project writes to for members only', () => {
    const caches: CacheSubscriptionItem[] = [
      { id: 'c1', name: 'main', display_name: 'Main', public: false, mode: 'ReadWrite', status: 'active', managed: false, sign_outputs: true, approvers: [] },
      { id: 'c2', name: 'upstream', display_name: 'Upstream', public: false, mode: 'ReadOnly', status: 'active', managed: false, sign_outputs: true, approvers: [] },
    ];
    const member = render(channelResponse(), ['viewProject'], caches);
    const text = copyFieldValues(member.root);
    expect(text).toContain('extra-substituters = https://gradient.example/cache/main');
    expect(text).toContain('extra-trusted-public-keys = main-1:key');
    expect(text).not.toContain('cache/upstream');
    TestBed.resetTestingModule();
    const visitor = render(channelResponse(), [], caches);
    expect(visitor.getSubscribedCaches).not.toHaveBeenCalled();
  });
});
