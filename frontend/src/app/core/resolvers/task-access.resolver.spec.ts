/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRouteSnapshot, convertToParamMap } from '@angular/router';
import { Observable, firstValueFrom, of } from 'rxjs';
import { TasksService } from '@core/services/tasks.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import {
  taskAccessResolver,
  TaskAccessData,
} from './task-access.resolver';
import { TaskDetailsResponse } from '@core/models';

function snap(params: Record<string, string>): ActivatedRouteSnapshot {
  return { paramMap: convertToParamMap(params) } as ActivatedRouteSnapshot;
}

function runResolver(
  route: ActivatedRouteSnapshot,
): Promise<TaskAccessData> {
  const result = TestBed.runInInjectionContext(() =>
    taskAccessResolver(route, {} as never),
  ) as Observable<TaskAccessData>;
  return firstValueFrom(result);
}

describe('taskAccessResolver', () => {
  let getTask: ReturnType<typeof vi.fn>;

  const baseTask: TaskDetailsResponse = {
    id: 'p1',
    name: 'demo',
    display_name: 'Demo',
    description: '',
    repository: '',
    wildcard: '',
    active: true,
    created_at: '',
    keep_evaluations: 5,
    last_evaluations: [],
    last_check_at: '',
    queue: { building: 0, queued: 0 },
    branches: [],
    can_edit: true,
    permissions: ['editTask', 'triggerEvaluation'],
    can_trigger: true,
    kind: 'build_only',
    channel_branch: null,
    managed: false,
    source_repository: null,
  };

  beforeEach(() => {
    getTask = vi.fn(() => of(baseTask));
    TestBed.configureTestingModule({
      providers: [{ provide: TasksService, useValue: { getTask } }],
    });
  });

  it('fetches the task by route params and exposes access state', async () => {
    const data = await runResolver(snap({ project: 'acme', task: 'demo' }));
    expect(getTask).toHaveBeenCalledWith('acme', 'demo');
    expect(data.task).toBe(baseTask);
    expect(data.access).toEqual({ managed: false, canEdit: true, canTrigger: true });
  });

  it('propagates managed=true and can_edit=false into access', async () => {
    getTask.mockReturnValue(
      of({ ...baseTask, managed: true, can_edit: false, can_trigger: false }),
    );
    const data = await runResolver(snap({ project: 'acme', task: 'demo' }));
    expect(data.access).toEqual({ managed: true, canEdit: false, canTrigger: false });
  });

  it('propagates can_trigger independently of can_edit (TriggerEvaluation-only caller)', async () => {
    getTask.mockReturnValue(
      of({ ...baseTask, managed: true, can_edit: false, can_trigger: true }),
    );
    const data = await runResolver(snap({ project: 'acme', task: 'demo' }));
    expect(data.access).toEqual({ managed: true, canEdit: false, canTrigger: true });
  });

  it('unlinks the settings crumb for a user who cannot open the task settings', async () => {
    getTask.mockReturnValue(of({ ...baseTask, permissions: ['triggerEvaluation'] }));
    await runResolver(snap({ project: 'acme', task: 'demo' }));
    const crumbs = TestBed.inject(BreadcrumbsService);
    expect(crumbs.taskSettings('acme', 'demo')[3]).toEqual({ label: 'Settings', link: undefined });
  });
});
