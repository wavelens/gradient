/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { Observable, of, throwError } from 'rxjs';
import type { PendingForkCommit } from '@core/models';
import { NotifyService } from '@core/services/notify.service';
import { TasksService } from '@core/services/tasks.service';
import { ForkPullRequestApprovalComponent } from './fork-pull-request-approval.component';

const COMMIT: PendingForkCommit = {
  id: 'approval-1',
  pr_number: 7,
  author: 'external',
  commit: 'abcdef0123456789abcdef0123456789abcdef01',
  commit_message: 'Fix typo',
  created_at: '2026-12-04T12:00:00',
};

function render(commits: PendingForkCommit[], approval: Observable<string>) {
  const approvePullRequestCommit = vi.fn(() => approval);
  const listCommitsWaitingForApproval = vi.fn(() => of(commits));
  const notify = { success: vi.fn(), failure: vi.fn() };
  TestBed.configureTestingModule({
    imports: [ForkPullRequestApprovalComponent],
    providers: [
      { provide: TasksService, useValue: { approvePullRequestCommit, listCommitsWaitingForApproval } },
      { provide: NotifyService, useValue: notify },
    ],
  });
  const fixture = TestBed.createComponent(ForkPullRequestApprovalComponent);
  fixture.componentRef.setInput('project', 'acme');
  fixture.componentRef.setInput('task', 'app');
  const approved = vi.fn();
  fixture.componentInstance.approved.subscribe(approved);
  fixture.detectChanges();
  return { fixture, root: fixture.nativeElement as HTMLElement, approvePullRequestCommit, notify, approved };
}

describe('ForkPullRequestApprovalComponent', () => {
  it('approves a listed commit and takes it off the list', () => {
    const { fixture, root, approvePullRequestCommit, approved } = render([COMMIT], of('Success'));
    expect(root.textContent).toContain('Pull request #7 by external');

    root.querySelector('button')!.click();
    fixture.detectChanges();

    expect(approvePullRequestCommit).toHaveBeenCalledWith('acme', 'app', 'approval-1');
    expect(approved).toHaveBeenCalledOnce();
    expect(root.querySelector('button')).toBeNull();
  });

  it('keeps a commit listed when its approval fails', () => {
    const { fixture, root, notify, approved } = render([COMMIT], throwError(() => new Error('refused')));

    root.querySelector('button')!.click();
    fixture.detectChanges();

    expect(notify.failure).toHaveBeenCalledOnce();
    expect(approved).not.toHaveBeenCalled();
    expect(root.querySelector('button')?.disabled).toBe(false);
  });

  it('shows nothing when no commit waits', () => {
    const { root } = render([], of('Success'));
    expect(root.textContent?.trim()).toBe('');
  });
});
